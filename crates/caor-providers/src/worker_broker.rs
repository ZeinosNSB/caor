use std::ffi::CString;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use caor_engine::engine::{Engine, FakeProvider};
use caor_engine::history::HistoryId;
use caor_engine::protocol::{MAX_COMMAND, ScopedRequest, failure, read_line};

const READ_LIMIT_BYTES: u64 = 64 * 1024;
const CONCURRENT_CALLS: usize = 4;

pub struct WorkerBroker {
    done: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WorkerBroker {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        socket_path: &Path,
        engine: Engine,
        fake: Arc<FakeProvider>,
        grant_token: String,
        attempt_id: Option<i64>,
        work_root: PathBuf,
        writable_worktree: Option<PathBuf>,
        allowed_scopes: Vec<String>,
    ) -> Result<Self> {
        let (automatic_history, allow_validation_exec, allow_judge_eval) =
            if let Some(id) = attempt_id {
                let db = engine.connect()?;
                let auto_hist = caor_engine::verification::review_candidate(&db, id)?
                    .map(|_| caor_engine::history::History::load(&db).map(|h| h.id))
                    .transpose()?;
                let item = caor_engine::engine::assignment(&db, id)?;
                let (val_exec, judge_eval) = super::mcp::worker_capability_flags(
                    item.worker_scope.as_ref(),
                    item.worker_role.as_ref(),
                );
                (auto_hist, val_exec, judge_eval)
            } else {
                (
                    engine.automatic_supervisor_history(&grant_token)?,
                    false,
                    false,
                )
            };
        let listener = UnixListener::bind(socket_path).context("bind worker broker socket")?;
        fs::set_permissions(socket_path, Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let done = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&done);
        let thread = thread::spawn(move || {
            let mut workers: Vec<JoinHandle<()>> = Vec::new();
            while !stop.load(Ordering::Acquire) {
                workers.retain(|worker| !worker.is_finished());
                match listener.accept() {
                    Ok((stream, _)) if workers.len() < CONCURRENT_CALLS => {
                        let engine = engine.clone();
                        let fake = Arc::clone(&fake);
                        let token = grant_token.clone();
                        let work_root = work_root.clone();
                        let wt = writable_worktree.clone();
                        let scopes = allowed_scopes.clone();
                        let closed_flag = Arc::clone(&closed);
                        let history = automatic_history.clone();
                        workers.push(thread::spawn(move || {
                            let _ = handle_connection(
                                stream,
                                &engine,
                                &fake,
                                &token,
                                attempt_id,
                                &work_root,
                                wt.as_deref(),
                                &scopes,
                                &closed_flag,
                                history.as_ref(),
                                allow_validation_exec,
                                allow_judge_eval,
                            );
                        }));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            closed.store(true, Ordering::Release);
            for worker in workers {
                let _ = worker.join();
            }
        });
        Ok(Self {
            done,
            thread: Some(thread),
        })
    }
}

impl Drop for WorkerBroker {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn validate_rel_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim().trim_start_matches("./");
    if trimmed.is_empty() || trimmed.starts_with('/') {
        return None;
    }
    let path = Path::new(trimmed);
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) if !part.as_bytes().eq_ignore_ascii_case(b".git") => {
                out.push(part)
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn path_in_scope(rel: &Path, allowed_scopes: &[String]) -> bool {
    if allowed_scopes.is_empty() || allowed_scopes.iter().any(|s| s == ".") {
        return true;
    }
    allowed_scopes.iter().any(|s| {
        let scope = Path::new(s.trim().trim_start_matches("./"));
        rel == scope || rel.starts_with(scope)
    })
}

fn open_under(root: &Path, rel: &Path, write: bool) -> Result<File> {
    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let mut parent = OpenOptions::new()
        .read(true)
        .custom_flags(dir_flags)
        .open(root)?;
    let mut components = rel.iter().peekable();
    while let Some(part) = components.next() {
        let name = CString::new(part.as_bytes())?;
        let leaf = components.peek().is_none();
        let flags = if leaf {
            (if write {
                libc::O_WRONLY | libc::O_CREAT
            } else {
                libc::O_RDONLY
            }) | libc::O_NOFOLLOW
                | libc::O_CLOEXEC
                | libc::O_NONBLOCK
        } else {
            dir_flags
        };
        if !leaf && write {
            // A concurrent creator may win; openat still verifies the entry.
            unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o755) };
        }
        let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags, 0o644) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let file = unsafe { File::from_raw_fd(fd) };
        if leaf {
            let metadata = file.metadata()?;
            anyhow::ensure!(
                metadata.is_file() && metadata.nlink() == 1,
                "expected a private regular inode"
            );
            return Ok(file);
        }
        parent = file;
    }
    anyhow::bail!("missing worker path")
}

#[allow(clippy::too_many_arguments)]
fn handle_connection(
    mut stream: UnixStream,
    engine: &Engine,
    fake: &FakeProvider,
    grant_token: &str,
    attempt_id: Option<i64>,
    work_root: &Path,
    writable_worktree: Option<&Path>,
    allowed_scopes: &[String],
    closed: &AtomicBool,
    automatic_history: Option<&HistoryId>,
    allow_validation_exec: bool,
    allow_judge_eval: bool,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(&stream);
    let line = read_line(&mut reader, MAX_COMMAND)?;
    let mut packet: Value = serde_json::from_slice(&line)?;
    if let Some(inner) = packet.get("request").cloned()
        && packet.get("grant").is_some()
        && inner.is_object()
    {
        packet = inner;
    }

    let active = || {
        !closed.load(Ordering::Acquire)
            && engine.worker_broker_grant_active(grant_token, attempt_id)
    };
    if packet.get("request_id").and_then(Value::as_str) == Some("managed-scope-readiness")
        && packet.get("op").and_then(Value::as_str) == Some("inbox.list")
    {
        if !active() {
            serde_json::to_writer(&mut stream, &json!({"ready": false}))?;
            stream.write_all(b"\n")?;
            return Ok(());
        }
        let scoped: ScopedRequest = serde_json::from_value(json!({
            "grant": grant_token,
            "request": packet,
        }))?;
        let reply = engine.handle_scoped(scoped, fake)?;
        // A returning Supervisor already has durable feedback in its inbox.
        let ready = reply["ok"] == true
            && reply["result"]["items"]
                .as_array()
                .is_some_and(|items| attempt_id.is_none() || items.is_empty());
        serde_json::to_writer(&mut stream, &json!({"ready": ready}))?;
        stream.write_all(b"\n")?;
        return Ok(());
    }

    let req_id = packet
        .get("request_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let op = packet
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let is_writable = writable_worktree.is_some();

    let allowed = if attempt_id.is_some() {
        match op.as_str() {
            "inbox.list" | "assignment.get" | "message.ack" | "report.submit"
            | "intervention.ask" => true,
            "candidate.inspect" => automatic_history.is_some(),
            "repo.read" => automatic_history.is_none(),
            "worktree.test" => is_writable || allow_validation_exec,
            "worktree.write" | "git.candidate_commit" => is_writable,
            "judge.evaluate" => allow_judge_eval,
            _ => false,
        }
    } else {
        super::supervisor_tools(automatic_history.is_some()).any(|tool| tool.op == op)
    };

    let reply = if !allowed || !active() {
        failure(
            req_id.as_deref(),
            "DENIED_OPERATION",
            "operation not permitted for this worker broker",
        )
    } else if op == "repo.read" {
        // Intentional design: read-only workers may read across the repo for context;
        // confinement relies on validate_rel_path + open_under (O_NOFOLLOW, no link escapes).
        let rel_str = packet
            .pointer("/body/path")
            .and_then(Value::as_str)
            .unwrap_or("");
        let result = (|| -> Result<Vec<u8>> {
            let rel = validate_rel_path(rel_str).context("invalid repo path")?;
            let file = open_under(writable_worktree.unwrap_or(work_root), &rel, false)?;
            let mut contents = Vec::new();
            file.take(READ_LIMIT_BYTES).read_to_end(&mut contents)?;
            Ok(contents)
        })();
        match result {
            Ok(bytes) => json!({
                "v": 1,
                "request_id": req_id,
                "ok": true,
                "result": { "path": rel_str, "content": String::from_utf8_lossy(&bytes) }
            }),
            Err(_) => failure(
                req_id.as_deref(),
                "SCOPE_VIOLATION",
                "file unavailable within scope",
            ),
        }
    } else if op == "worktree.write" {
        let wt = writable_worktree.expect("checked is_writable");
        let rel_str = packet
            .pointer("/body/path")
            .and_then(Value::as_str)
            .unwrap_or("");
        let content = packet
            .pointer("/body/content")
            .and_then(Value::as_str)
            .unwrap_or("");
        match validate_rel_path(rel_str) {
            Some(rel) if path_in_scope(&rel, allowed_scopes) => {
                match engine.write_worker_file(grant_token, wt, || {
                    let mut file = open_under(wt, &rel, true)?;
                    file.set_len(0)?;
                    file.write_all(content.as_bytes())?;
                    Ok(())
                }) {
                    Ok(()) => json!({
                        "v": 1,
                        "request_id": req_id,
                        "ok": true,
                        "result": {
                            "written": rel_str,
                            "bytes": content.len(),
                        }
                    }),
                    Err(err) => failure(req_id.as_deref(), "SCOPE_VIOLATION", &err.to_string()),
                }
            }
            _ => failure(
                req_id.as_deref(),
                "SCOPE_VIOLATION",
                "path outside assigned writable work_scope",
            ),
        }
    } else if op == "worktree.test" {
        let target_root = writable_worktree.unwrap_or(work_root);
        let argv = match packet.pointer("/body/test_argv").and_then(Value::as_array) {
            Some(arr) => arr
                .iter()
                .map(Value::as_str)
                .collect::<Option<Vec<_>>>()
                .map(|items| items.into_iter().map(str::to_owned).collect::<Vec<_>>()),
            None => Some(Vec::new()),
        };
        match argv {
            None => failure(
                req_id.as_deref(),
                "INVALID_REQUEST",
                "test_argv must contain only strings",
            ),
            Some(argv) if argv.is_empty() => {
                failure(req_id.as_deref(), "INVALID_REQUEST", "missing test_argv")
            }
            Some(argv) => {
                run_worktree_test(req_id.as_deref(), target_root, &argv, || Ok(!active()))
            }
        }
    } else {
        if op == "git.candidate_commit"
            && let Some(wt) = writable_worktree
            && let Some(body) = packet.get_mut("body").and_then(Value::as_object_mut)
        {
            body.insert(
                "worktree_path".into(),
                Value::String(wt.to_string_lossy().into_owned()),
            );
            if let Some(aid) = attempt_id {
                body.insert("attempt_id".into(), json!(aid));
            }
        }
        if let Some(history) = automatic_history
            && let Some(request) = packet.as_object_mut()
        {
            request.entry("history").or_insert_with(|| json!(history));
        }
        let envelope = json!({"grant":grant_token,"request":packet});
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let scoped: Result<ScopedRequest, _> = serde_json::from_value(envelope.clone());
            let res = match scoped {
                Ok(req) => match engine.handle_scoped(req, fake) {
                    Ok(res) => res,
                    Err(err) => failure(req_id.as_deref(), "UNAVAILABLE", &err.to_string()),
                },
                Err(err) => failure(req_id.as_deref(), "INVALID_REQUEST", &err.to_string()),
            };
            if op == "git.candidate_commit"
                && res["error"]["code"] == "GIT_AUTHOR_BUSY"
                && Instant::now() < deadline
            {
                // Another resource holds the shared repo fence. This request
                // was rejected inside T1 and has no accepted intent to replay.
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            if op == "report.submit"
                && res["ok"] == true
                && packet.pointer("/body/kind").and_then(Value::as_str) == Some("final")
            {
                closed.store(true, Ordering::Release);
            }
            break res;
        }
    };

    if let Some(id) = attempt_id {
        let activity_op = match op.as_str() {
            "repo.read" => Some(caor_protocol::observability::ActivityOp::Read),
            "worktree.write" => Some(caor_protocol::observability::ActivityOp::Modify),
            "worktree.test" => Some(caor_protocol::observability::ActivityOp::Test),
            "git.candidate_commit" => Some(caor_protocol::observability::ActivityOp::Commit),
            _ => None,
        };
        if let Some(act_op) = activity_op {
            let file_path = packet
                .pointer("/body/path")
                .and_then(Value::as_str)
                .unwrap_or(".");
            let tool_status = if reply["ok"] == true {
                caor_protocol::observability::ActivityStatus::Ok
            } else if reply["error"]["code"] == "DENIED" {
                caor_protocol::observability::ActivityStatus::Denied
            } else {
                caor_protocol::observability::ActivityStatus::Error
            };
            let _ = engine.record_activity(&caor_engine::activity::RecordActivityInput {
                attempt_id: id,
                provider_run_id: None,
                session_id: None,
                source: caor_protocol::observability::ActivitySource::WorkerBroker,
                tier: caor_protocol::observability::ActivityTier::Observed,
                op: act_op,
                file_path,
                tool_name: Some(op.as_str()),
                tool_status,
                ts_ms: None,
            });
        }
    }

    if let Some(id) = attempt_id
        && reply["ok"] == true
        && matches!(
            op.as_str(),
            "message.ack"
                | "repo.read"
                | "worktree.write"
                | "worktree.test"
                | "git.candidate_commit"
                | "report.submit"
        )
    {
        caor_engine::liveness::touch_progress_best_effort(engine, id);
    }

    serde_json::to_writer(&mut stream, &reply)?;
    stream.write_all(b"\n")?;
    Ok(())
}

fn run_worktree_test(
    req_id: Option<&str>,
    wt: &Path,
    argv: &[String],
    cancelled: impl FnMut() -> Result<bool>,
) -> Value {
    match caor_engine::verification::diagnostic(wt, argv, cancelled) {
        Ok(exit) => json!({
            "v":1,"request_id":req_id,"ok":exit==Some(0),
            "result":{"exit_code":exit.unwrap_or(-1),"output":""}
        }),
        Err(_) => failure(
            req_id,
            "UNAVAILABLE",
            "isolated diagnostic execution failed",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn confined_files_are_regular_and_git_metadata_is_excluded() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("worktree");
        fs::create_dir(&root).unwrap();
        let outside = temp.path().join("other");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("marker"), b"synthetic").unwrap();
        symlink(&outside, root.join("symbolic")).unwrap();
        fs::hard_link(outside.join("marker"), root.join("linked")).unwrap();
        assert!(validate_rel_path("dir/.git/index").is_none());
        assert!(open_under(&root, Path::new("symbolic/new/file"), true).is_err());
        assert!(!outside.join("new").exists());
        assert!(open_under(&root, Path::new("linked"), false).is_err());
        assert!(open_under(&root, Path::new("linked"), true).is_err());
        let mut created = open_under(&root, Path::new("nested/file"), true).unwrap();
        created.write_all(b"expected").unwrap();
        assert_eq!(fs::read(root.join("nested/file")).unwrap(), b"expected");
    }

    #[test]
    fn bound_broker_rechecks_revocation_and_attempt_for_local_reads() {
        let temp = tempfile::tempdir().unwrap();
        let engine = Engine::initialize(temp.path()).unwrap();
        let db = engine.connect().unwrap();
        let grant = "a".repeat(64);
        db.execute_batch(
            "INSERT INTO objective VALUES (1,'Synthetic','Evidence');
             INSERT INTO task(id,objective_id,revision,brief,criterion,state)
                  VALUES (1,1,1,'Fixture','Criterion','queued');
             INSERT INTO attempt(id,task_id,task_rev,state) VALUES (1,1,1,'queued');",
        )
        .unwrap();
        db.execute(
            "INSERT INTO agent_grant(objective_id,role,attempt_id,task_rev,token)
                    VALUES(1,'worker',1,1,?1)",
            [&grant],
        )
        .unwrap();
        let fake = FakeProvider::new(temp.path()).unwrap();
        fs::write(temp.path().join("input"), "synthetic").unwrap();
        let active = AtomicBool::new(false);
        let call = |attempt| {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.write_all(b"{\"v\":1,\"request_id\":\"read\",\"op\":\"repo.read\",\"body\":{\"path\":\"input\"}}\n").unwrap();
            handle_connection(
                server,
                &engine,
                &fake,
                &grant,
                attempt,
                temp.path(),
                None,
                &[],
                &active,
                None,
                false,
                false,
            )
            .unwrap();
            serde_json::from_reader::<_, Value>(client).unwrap()
        };
        assert_eq!(call(Some(1))["result"]["content"], "synthetic");
        assert_eq!(call(Some(2))["error"]["code"], "DENIED_OPERATION");
        db.execute("UPDATE agent_grant SET revoked=1", []).unwrap();
        assert_eq!(call(Some(1))["error"]["code"], "DENIED_OPERATION");
    }

    #[test]
    fn broker_gates_validation_and_judge_ops_without_widening_writes() {
        let temp = tempfile::tempdir().unwrap();
        let engine = Engine::initialize(temp.path()).unwrap();
        let db = engine.connect().unwrap();
        let grant = "b".repeat(64);
        db.execute_batch(
            "INSERT INTO objective VALUES (1,'Synthetic','Evidence');
             INSERT INTO task(id,objective_id,revision,brief,criterion,state)
                  VALUES (1,1,1,'Fixture','Criterion','queued');
             INSERT INTO attempt(id,task_id,task_rev,state) VALUES (1,1,1,'queued');",
        )
        .unwrap();
        db.execute(
            "INSERT INTO agent_grant(objective_id,role,attempt_id,task_rev,token)
                    VALUES(1,'worker',1,1,?1)",
            [&grant],
        )
        .unwrap();
        let fake = FakeProvider::new(temp.path()).unwrap();
        let active = AtomicBool::new(false);
        let send = |packet: &str, allow_val: bool, allow_judge: bool| {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.write_all(packet.as_bytes()).unwrap();
            client.write_all(b"\n").unwrap();
            handle_connection(
                server,
                &engine,
                &fake,
                &grant,
                Some(1),
                temp.path(),
                None,
                &[],
                &active,
                None,
                allow_val,
                allow_judge,
            )
            .unwrap();
            serde_json::from_reader::<_, Value>(client).unwrap()
        };

        // Verifier (allow_validation_exec = true, writable = None)
        let write_req = r#"{"v":1,"request_id":"w","op":"worktree.write","body":{"path":"a.txt","content":"x"}}"#;
        let commit_req =
            r#"{"v":1,"request_id":"c","op":"git.candidate_commit","body":{"message":"m"}}"#;
        let judge_req = r#"{"v":1,"request_id":"j","op":"judge.evaluate","body":{}}"#;
        let test_missing_argv = r#"{"v":1,"request_id":"t","op":"worktree.test","body":{}}"#;

        assert_eq!(
            send(write_req, true, false)["error"]["code"],
            "DENIED_OPERATION"
        );
        assert_eq!(
            send(commit_req, true, false)["error"]["code"],
            "DENIED_OPERATION"
        );
        assert_eq!(
            send(judge_req, true, false)["error"]["code"],
            "DENIED_OPERATION"
        );
        // Allowed past DENY check (fails with INVALID_REQUEST due to empty test_argv).
        assert_eq!(
            send(test_missing_argv, true, false)["error"]["code"],
            "INVALID_REQUEST"
        );
        // Non-string element in test_argv fails closed with INVALID_REQUEST.
        let test_bad_argv = r#"{"v":1,"request_id":"tb","op":"worktree.test","body":{"test_argv":["/bin/true",123]}}"#;
        assert_eq!(
            send(test_bad_argv, true, false)["error"]["code"],
            "INVALID_REQUEST"
        );

        // Judge (allow_judge_eval = true, writable = None)
        assert_eq!(
            send(write_req, false, true)["error"]["code"],
            "DENIED_OPERATION"
        );
        assert_eq!(
            send(commit_req, false, true)["error"]["code"],
            "DENIED_OPERATION"
        );
        assert_eq!(
            send(test_missing_argv, false, true)["error"]["code"],
            "DENIED_OPERATION"
        );
        // Allowed past DENY check (not DENIED_OPERATION).
        assert_ne!(
            send(judge_req, false, true)["error"]["code"],
            "DENIED_OPERATION"
        );
    }
}
