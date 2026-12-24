//! The engine binding needed before a native RPC can acquire assignment authority.
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;
use std::{
    io::{self, Write},
    os::fd::AsRawFd,
    process::ChildStdin,
};

use crate::provider_runs::Run;
use caor_engine::{
    engine::{Engine, event},
    history::{History, HistoryId},
};

pub(super) struct SessionBinding {
    engine: Engine,
    history: HistoryId,
    run_id: i64,
    stable_id: String,
    grant_id: i64,
    attempt_id: Option<i64>,
}

impl SessionBinding {
    pub(super) fn load(engine: Engine, run: &Run) -> Result<Self> {
        let history = engine.history_id()?;
        let stable_id = engine.connect()?.query_row(
            "SELECT stable_id FROM run_identity WHERE run_id=?1 AND grant_id=?2 AND origin_generation=?3",
            params![run.id, run.grant_id, history.generation],
            |row| row.get(0),
        )?;
        Ok(Self {
            engine,
            history,
            run_id: run.id,
            stable_id,
            grant_id: run.grant_id,
            attempt_id: run.attempt_id,
        })
    }

    pub(super) fn current(&self, db: &Connection, session_id: Option<&str>) -> Result<bool> {
        let history = History::load(db)?;
        if self.engine.restore_quarantined()
            || history.mode != "active"
            || history.id != self.history
        {
            return Ok(false);
        }
        Ok(db.query_row(
            "SELECT EXISTS(
             SELECT 1 FROM provider_run r
             JOIN run_identity ri ON ri.run_id=r.id AND ri.grant_id=r.grant_id
             JOIN agent_grant g ON g.id=r.grant_id AND g.role=r.role AND g.revoked=0
             JOIN grant_identity gi ON gi.grant_id=g.id AND gi.origin_generation=ri.origin_generation
             JOIN provider_session s ON s.grant_id=g.id AND s.provider=r.provider AND s.profile_revision=r.profile_revision
             LEFT JOIN attempt a ON a.id=g.attempt_id
             LEFT JOIN attempt_identity ai ON ai.attempt_id=a.id AND ai.origin_generation=ri.origin_generation
             LEFT JOIN task t ON t.id=a.task_id
             WHERE r.id=?1 AND r.grant_id=?2 AND r.state='ready'
             AND ri.stable_id=?3 AND ri.origin_generation=?4 AND s.session_id=?5
             AND g.attempt_id IS ?6 AND gi.attempt_id IS ?6
             AND (r.role='supervisor' OR (a.state='active' AND a.cancel_requested=0
                 AND ai.attempt_id IS NOT NULL AND a.task_rev=g.task_rev
                 AND t.revision=g.task_rev AND t.objective_id=g.objective_id)))",
            params![self.run_id, self.grant_id, self.stable_id, self.history.generation, session_id, self.attempt_id],
            |row| row.get(0),
        )?)
    }

    pub(super) fn submit(
        &self,
        session_id: Option<&str>,
        stdin: &mut ChildStdin,
        frame: &Value,
        failpoint: impl Fn(&str) -> bool,
    ) -> Result<Submission> {
        let mut db = self.engine.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !self.current(&tx, session_id)? {
            return Ok(Submission::ScopeLost);
        }
        event(&tx, "provider.prompt_authorized", self.run_id)?;
        tx.commit()?;
        if failpoint("prompt_authorized") {
            return Ok(Submission::Uncertain);
        }
        if !self.current(&db, session_id)? {
            return Ok(Submission::ScopeLost);
        }
        // Release the SQLite connection/lock before performing a bounded pipe write.
        // The durable `provider.prompt_authorized` event records intent prior to I/O
        // so operators can detect uncertain handoffs after a crash or timeout.
        drop(db);
        match write_rpc_frame(stdin, frame) {
            Ok(()) => {
                if failpoint("prompt_written") {
                    return Ok(Submission::Uncertain);
                }
                let Ok(mut db) = self.engine.connect() else {
                    return Ok(Submission::Uncertain);
                };
                let Ok(tx) = db.transaction_with_behavior(TransactionBehavior::Immediate) else {
                    return Ok(Submission::Uncertain);
                };
                let Ok(still_current) = self.current(&tx, session_id) else {
                    return Ok(Submission::Uncertain);
                };
                if event(&tx, "provider.prompt_submitted", self.run_id).is_err()
                    || tx.commit().is_err()
                {
                    return Ok(Submission::Uncertain);
                }
                if !still_current {
                    return Ok(Submission::ScopeLost);
                }
                Ok(Submission::Submitted)
            }
            Err(RpcWriteError::NotStarted(err)) => Err(err),
            Err(RpcWriteError::AfterStart(_)) => Ok(Submission::Uncertain),
        }
    }

    pub(super) fn note_declined_approval(&self, session: Option<&str>) -> Result<()> {
        let mut db = self.engine.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if self.current(&tx, session)? {
            caor_engine::intervention::record_blocked(
                &tx,
                caor_engine::intervention::BlockedObservation::NativeApprovalDeclined {
                    run_id: self.run_id,
                },
            )?;
            event(&tx, "provider.native_approval_declined", self.run_id)?;
            tx.execute(
                "UPDATE provider_run SET reason='native_approval_declined' WHERE id=?1",
                [self.run_id],
            )?;
            if let Some(attempt_id) = tx
                .query_row(
                    "SELECT g.attempt_id FROM provider_run pr JOIN agent_grant g ON g.id = pr.grant_id WHERE pr.id = ?1 AND g.attempt_id IS NOT NULL",
                    [self.run_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
            {
                caor_engine::liveness::mark_blocked(
                    &tx,
                    attempt_id,
                    "native_approval_declined",
                    caor_engine::liveness::now_secs(),
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

pub(super) enum Submission {
    ScopeLost,
    Uncertain,
    Submitted,
}

pub(super) fn nonblocking(stdin: &ChildStdin) -> io::Result<()> {
    let fd = stdin.as_raw_fd();
    // SAFETY: ChildStdin owns this open pipe descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

const MAX_RPC_FRAME_BYTES: usize = 1024 * 1024;

enum RpcWriteError {
    NotStarted(anyhow::Error),
    AfterStart(anyhow::Error),
}

fn write_rpc_frame(
    stdin: &mut ChildStdin,
    payload: &Value,
) -> std::result::Result<(), RpcWriteError> {
    let mut frame = serde_json::to_vec(payload).map_err(|e| RpcWriteError::NotStarted(e.into()))?;
    frame.push(b'\n');
    if frame.len() > MAX_RPC_FRAME_BYTES {
        return Err(RpcWriteError::NotStarted(anyhow::anyhow!(
            "native control frame exceeds {MAX_RPC_FRAME_BYTES} byte limit ({} bytes)",
            frame.len()
        )));
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    let mut written = 0usize;
    let classify = |written: usize, err: anyhow::Error| {
        if written == 0 {
            RpcWriteError::NotStarted(err)
        } else {
            RpcWriteError::AfterStart(err)
        }
    };
    while written < frame.len() {
        match stdin.write(&frame[written..]) {
            Ok(0) => {
                return Err(classify(
                    written,
                    anyhow::anyhow!("native pipe closed during RPC write"),
                ));
            }
            Ok(n) => written += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return Err(classify(
                        written,
                        anyhow::anyhow!("native pipe write timed out"),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            Err(err) => return Err(classify(written, err.into())),
        }
    }
    Ok(())
}

pub(super) fn send_rpc(stdin: &mut ChildStdin, payload: &Value) -> Result<()> {
    match write_rpc_frame(stdin, payload) {
        Ok(()) => Ok(()),
        Err(RpcWriteError::NotStarted(err) | RpcWriteError::AfterStart(err)) => Err(err),
    }
}
