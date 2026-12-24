use super::*;

pub(super) struct Bridge {
    done: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

#[derive(Default)]
pub(super) struct BridgeProof {
    readiness: AtomicBool,
    assignment: AtomicBool,
}

impl Bridge {
    pub(super) fn start(
        listener: UnixListener,
        engine: Engine,
        fake: Arc<FakeProvider>,
        token: String,
        worker: bool,
        proof: Arc<BridgeProof>,
    ) -> Self {
        let done = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&done);
        let thread = thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let deadline = Some(Duration::from_secs(1));
                        if stream.set_read_timeout(deadline).is_err()
                            || stream.set_write_timeout(deadline).is_err()
                        {
                            continue;
                        }
                        let result = read_line(&mut BufReader::new(&stream), MAX_COMMAND)
                            .ok()
                            .and_then(|line| serde_json::from_slice::<Value>(&line).ok());
                        let Some(packet) = result else { continue };
                        let id = packet["request_id"].as_str();
                        let op = packet["op"].as_str();
                        let allowed =
                            op == Some("role.discover") || (worker && op == Some("assignment.get"));
                        let reply = if !allowed {
                            failure(
                                id,
                                "DENIED_OFFLINE_TOOL",
                                "the offline probe grants only scoped read operations",
                            )
                        } else {
                            serde_json::from_value(packet.clone())
                                .ok()
                                .and_then(|request| {
                                    engine
                                        .handle_scoped(
                                            ScopedRequest {
                                                grant: token.clone(),
                                                request,
                                            },
                                            &fake,
                                        )
                                        .ok()
                                })
                                .unwrap_or_else(|| {
                                    failure(id, "UNAVAILABLE", "scoped IPC could not complete")
                                })
                        };
                        if serde_json::to_writer(&mut stream, &reply).is_ok()
                            && stream.write_all(b"\n").is_ok()
                            && reply["ok"] == true
                        {
                            match (id, op) {
                                (Some("managed-offline-readiness"), Some("role.discover")) => {
                                    proof.readiness.store(true, Ordering::Release)
                                }
                                (Some("managed-offline-assignment"), Some("assignment.get")) => {
                                    proof.assignment.store(true, Ordering::Release)
                                }
                                _ => {}
                            }
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10))
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            done,
            thread: Some(thread),
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

use crate::Observation;

impl crate::ProviderInvocation for Invocation {
    fn provider_id(&self) -> caor_engine::protocol::ProviderId {
        caor_engine::protocol::ProviderId::Omp
    }

    fn grant_id(&self) -> i64 {
        self.grant_id
    }

    fn attempt_id(&self) -> Option<i64> {
        self.attempt_id
    }

    fn cli_version(&self) -> Result<&str> {
        self.cli_version
            .as_deref()
            .context("missing OMP CLI version observation")
    }

    fn observe(&mut self, stop_requested: bool) -> Result<Observation> {
        Ok(Invocation::observe(self, stop_requested))
    }

    fn start_turn(&mut self) -> Result<()> {
        Invocation::start_turn(self)
    }

    fn close_control(&mut self, reason: &'static str) {
        Invocation::close_control(self, reason)
    }
}

pub struct Invocation {
    pub(super) process: OutputProcess,
    pub(super) input: Option<ChildStdin>,
    pub(super) _bridge: Option<Bridge>,
    pub(super) _worker_broker: Option<WorkerBroker>,
    pub(super) _relay: Option<OutputProcess>,
    pub(super) _root: Option<TempDir>,
    pub(super) driver_summary_path: Option<PathBuf>,
    pub(super) turn_timeout: Duration,
    pub(super) proof: Arc<BridgeProof>,
    pub grant_id: i64,
    pub attempt_id: Option<i64>,
    pub(super) continuation: bool,
    pub(super) automatic_supervisor: bool,
    pub cli_version: Option<String>,
    pub(super) session: Option<String>,
    pub(super) ready: bool,
    pub(super) verification_requested: bool,
    pub(super) verified: bool,
    pub(super) stop_reason: Option<&'static str>,
    pub(super) deadline: Instant,
}

impl Invocation {
    fn uses_rpc_driver(&self) -> bool {
        self.driver_summary_path.is_some()
    }

    pub fn start_turn(&mut self) -> Result<()> {
        if self.uses_rpc_driver() {
            writeln!(
                self.input
                    .as_mut()
                    .context("rehearsal RPC control pipe closed")?,
                "go"
            )?;
            self.deadline = Instant::now() + self.turn_timeout;
        }
        Ok(())
    }

    pub fn close_control(&mut self, reason: &'static str) {
        self.stop_reason = Some(reason);
        self.input.take();
        self.deadline = Instant::now() + STOP_TIMEOUT;
    }

    fn observe_driver(&mut self) -> Option<Observation> {
        let output = self.driver_summary_path.as_ref()?;
        let line = self.process.messages.try_recv().ok()?;
        let message: Value = serde_json::from_slice(&line).ok()?;
        if !self.ready
            && let Some(session) = message["managed_session"].as_str()
        {
            if self.cli_version.is_none() {
                self.cli_version = message["cli_version"]
                    .as_str()
                    .filter(|version| caor_engine::provider_catalog::valid_cli_version(version))
                    .map(str::to_owned);
                if self.cli_version.is_none() {
                    self.close_control("missing_cli_version");
                    return Some(Observation::Pending);
                }
            }
            self.ready = true;
            self.session = Some(session.into());
            return Some(Observation::Ready(session.into()));
        }
        let scope_evidence = message["read"].as_array().is_some_and(|items| {
            if self.attempt_id.is_some() {
                worker_scope_evidence(items)
            } else {
                supervisor_scope_evidence(items, self.continuation, self.automatic_supervisor)
            }
        });
        if self.ready
            && !self.verified
            && message["session_before"].as_str() == self.session.as_deref()
            && message["session_after"] == message["session_before"]
            && message["agent_starts"] == 1
            && scope_evidence
            && fs::write(output, line).is_ok()
        {
            self.verified = true;
            self.input.take();
            self.deadline = Instant::now() + STOP_TIMEOUT;
            return Some(Observation::ScopeVerified);
        }
        self.deadline = Instant::now();
        None
    }

    pub fn observe(&mut self, stop: bool) -> Observation {
        if !stop
            && self.uses_rpc_driver()
            && let Some(evidence) = self.observe_driver()
        {
            return evidence;
        }
        match self.process.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return Observation::Finished {
                        state: "uncertain",
                        reason: "abnormal_wrapper_exit_unverified",
                        code: status.code(),
                    };
                }
                let reason = self.stop_reason.unwrap_or(if self.ready {
                    "process_exited"
                } else {
                    "exit_before_readiness"
                });
                return Observation::Finished {
                    state: if self.verified
                        && matches!(
                            reason,
                            "operator_stop" | "process_exited" | "offline_lease_expired"
                        ) {
                        "exited"
                    } else {
                        "failed"
                    },
                    reason,
                    code: status.code(),
                };
            }
            Err(_) => {
                self.process.mark_lost();
                return Observation::Finished {
                    state: "uncertain",
                    reason: "process_observation_failed",
                    code: None,
                };
            }
            Ok(None) => {}
        }
        if self.stop_reason.is_some() {
            if Instant::now() >= self.deadline {
                // This command owns the sandbox child and its PID namespace.
                if self.process.kill().is_err() {
                    self.process.mark_lost();
                    return Observation::Finished {
                        state: "uncertain",
                        reason: "shutdown_unverified",
                        code: None,
                    };
                }
                match self.process.wait_bounded(STOP_TIMEOUT) {
                    Ok(status) => {
                        return Observation::Finished {
                            state: "uncertain",
                            reason: "forced_wrapper_exit_unverified",
                            code: status.code(),
                        };
                    }
                    Err(_) => {
                        self.process.mark_lost();
                        return Observation::Finished {
                            state: "uncertain",
                            reason: "shutdown_unverified",
                            code: None,
                        };
                    }
                }
            }
        } else if stop || Instant::now() >= self.deadline {
            self.stop_reason = Some(if stop {
                "operator_stop"
            } else if self.verified {
                "offline_lease_expired"
            } else if self.ready {
                "scope_verification_timed_out"
            } else {
                "readiness_timeout"
            });
            self.input.take();
            self.deadline = Instant::now() + STOP_TIMEOUT;
        } else if !self.uses_rpc_driver() {
            for line in self.process.messages.try_iter().take(8) {
                let Ok(message) = serde_json::from_slice::<Value>(&line) else {
                    continue;
                };
                if matches!(message["type"].as_str(), Some("agent_start" | "turn_start")) {
                    self.stop_reason = Some("unexpected_model_turn");
                    self.input.take();
                    self.deadline = Instant::now() + STOP_TIMEOUT;
                    return Observation::Pending;
                }
                if message["id"] == "engine-readiness"
                    && message["type"] == "response"
                    && message["success"] == true
                    && let Some(session) = message["data"]["sessionId"].as_str()
                    && !session.is_empty()
                    && session.len() <= 128
                    && session
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    self.session = Some(session.into());
                }
                if self.verification_requested
                    && !self.verified
                    && message["id"] == "engine-verify-session"
                {
                    if message["type"] == "response"
                        && message["success"] == true
                        && message["data"]["sessionId"].as_str() == self.session.as_deref()
                    {
                        self.verified = true;
                        self.deadline = Instant::now() + Duration::from_secs(60);
                        return Observation::ScopeVerified;
                    }
                    self.deadline = Instant::now();
                }
            }
            if !self.ready
                && self.proof.readiness.load(Ordering::Acquire)
                && let Some(session) = &self.session
            {
                self.ready = true;
                self.deadline = Instant::now() + Duration::from_secs(8);
                return Observation::Ready(session.clone());
            }
            if self.ready
                && !self.verification_requested
                && (self.attempt_id.is_none() || self.proof.assignment.load(Ordering::Acquire))
            {
                self.verification_requested = true;
                let sent = writeln!(
                    self.input.as_mut().expect("open provider RPC stdin"),
                    r#"{{"id":"engine-verify-session","type":"get_state"}}"#
                );
                if sent.is_err() {
                    self.deadline = Instant::now();
                }
            }
        }
        Observation::Pending
    }
}

fn supervisor_scope_evidence(items: &[Value], continuation: bool, automatic: bool) -> bool {
    if continuation {
        scope_evidence_for(
            items,
            &["supervisor.briefing", "supervisor.continuation_ack"],
        )
    } else if automatic {
        scope_evidence_for(items, &["supervisor.briefing", "automation.plan"])
    } else {
        scope_evidence_for(items, &["objective.get", "task.create"])
            || scope_evidence_for(items, &["supervisor.briefing", "task.create"])
    }
}

fn worker_scope_evidence(items: &[Value]) -> bool {
    scope_evidence_for(
        items,
        &[
            "inbox.list",
            "assignment.get",
            "message.ack",
            "report.submit",
        ],
    )
}

fn scope_evidence_for(items: &[Value], operations: &[&str]) -> bool {
    operations.iter().all(|&required| {
        items.iter().any(|item| {
            item["request"]["op"] == required
                && item["receipt"]["ok"] == true
                && item["request"]["request_id"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty() && item["receipt"]["request_id"] == id)
        })
    })
}

pub(super) fn build_work_mounts(
    work_mount_src: &Path,
    writable_worktree: bool,
    allowed_scopes: &[String],
) -> Result<Vec<(&'static str, PathBuf, PathBuf)>> {
    let full_repo_writable = writable_worktree && allowed_scopes.iter().any(|s| s == ".");
    let mut mounts = vec![(
        if full_repo_writable {
            "--bind"
        } else {
            "--ro-bind"
        },
        work_mount_src.to_path_buf(),
        PathBuf::from("/work"),
    )];
    if writable_worktree && !full_repo_writable {
        let work_canon = work_mount_src.canonicalize()?;
        for scope in allowed_scopes {
            let rel = Path::new(scope);
            let safe = !scope.is_empty()
                && !rel.is_absolute()
                && rel.components().all(|c| match c {
                    std::path::Component::Normal(s) => !s.eq_ignore_ascii_case(".git"),
                    _ => false,
                });
            ensure!(safe, "invalid writable OMP scope mount: {scope}");
            let mut cur = work_mount_src.to_path_buf();
            let mut missing = false;
            for comp in rel.components() {
                cur.push(comp);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        ensure!(
                            !meta.file_type().is_symlink(),
                            "writable OMP scope path must not traverse a symlink: {scope}"
                        );
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        missing = true;
                        break;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            if !missing {
                let sub_canon = cur.canonicalize()?;
                let expected = work_canon.join(rel);
                ensure!(
                    sub_canon == expected && sub_canon.starts_with(&work_canon),
                    "writable OMP scope escapes worktree root: {scope}"
                );
                mounts.push(("--bind", sub_canon, Path::new("/work").join(rel)));
            }
        }
    }
    Ok(mounts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(op: &str) -> Value {
        json!({"request": {"op": op, "request_id": op},
               "receipt": {"ok": true, "request_id": op}})
    }

    #[test]
    fn supervisor_task_creation_cannot_substitute_for_continuation_ack() {
        let mut items = vec![receipt("objective.get"), receipt("task.create")];
        assert!(supervisor_scope_evidence(&items, false, false));
        items.push(receipt("supervisor.briefing"));
        assert!(!supervisor_scope_evidence(&items, true, false));
        items.push(receipt("supervisor.continuation_ack"));
        assert!(supervisor_scope_evidence(&items, true, false));
        items[3]["receipt"]["request_id"] = json!("other");
        assert!(!supervisor_scope_evidence(&items, true, false));
    }

    #[test]
    fn automatic_supervisor_requires_a_correlated_plan_receipt() {
        let mut items = vec![receipt("supervisor.briefing"), receipt("task.create")];
        assert!(!supervisor_scope_evidence(&items, false, true));
        items.push(receipt("automation.plan"));
        assert!(supervisor_scope_evidence(&items, false, true));
        assert!(!supervisor_scope_evidence(&items, true, true));
        items[2]["receipt"]["request_id"] = json!("other");
        assert!(!supervisor_scope_evidence(&items, false, true));
        items.push(receipt("supervisor.continuation_ack"));
        assert!(supervisor_scope_evidence(&items, true, true));
    }

    #[test]
    fn worker_scope_needs_each_successful_correlated_receipt_in_any_order() {
        let mut items = [
            receipt("inbox.list"),
            receipt("message.ack"),
            receipt("assignment.get"),
            receipt("inbox.list"),
            receipt("report.submit"),
        ];
        assert!(worker_scope_evidence(&items));
        items[1]["receipt"]["ok"] = json!(false);
        assert!(!worker_scope_evidence(&items));
        items[1]["receipt"]["ok"] = json!(true);
        items[1]["receipt"]["request_id"] = json!("different-request");
        assert!(!worker_scope_evidence(&items));
    }

    #[test]
    fn scoped_work_mounts_confine_omp_writers_to_allowed_subtrees() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("wt");
        let a = root.join("code/a");
        let b = root.join("code/b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();

        // Read-only worker gets only --ro-bind /work.
        let ro = build_work_mounts(&root, false, &["code/a".into()]).unwrap();
        assert_eq!(ro.len(), 1);
        assert_eq!(ro[0].0, "--ro-bind");
        assert_eq!(ro[0].2, PathBuf::from("/work"));

        // Scoped writer gets --ro-bind /work + --bind only on /work/code/a.
        let scoped = build_work_mounts(&root, true, &["code/a".into()]).unwrap();
        assert_eq!(scoped.len(), 2);
        assert_eq!(scoped[0].0, "--ro-bind");
        assert_eq!(scoped[0].2, PathBuf::from("/work"));
        assert_eq!(scoped[1].0, "--bind");
        assert_eq!(scoped[1].1, a.canonicalize().unwrap());
        assert_eq!(scoped[1].2, PathBuf::from("/work/code/a"));

        // Full-repo scope explicitly binds /work read-write.
        let full = build_work_mounts(&root, true, &[".".into()]).unwrap();
        assert_eq!(full.len(), 1);
        assert_eq!(full[0].0, "--bind");
        assert_eq!(full[0].2, PathBuf::from("/work"));

        // Reject traversal and .git scope mounts.
        assert!(build_work_mounts(&root, true, &["../escape".into()]).is_err());
        assert!(build_work_mounts(&root, true, &[".git".into()]).is_err());

        // Reject symlink scope path escaping worktree.
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let link = root.join("code/link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(build_work_mounts(&root, true, &["code/link".into()]).is_err());

        // Reject intermediate symlink pointing to another in-worktree scope (code/inlink -> b).
        let inlink = root.join("code/inlink");
        fs::create_dir_all(b.join("sub")).unwrap();
        std::os::unix::fs::symlink(&b, &inlink).unwrap();
        assert!(build_work_mounts(&root, true, &["code/inlink/sub".into()]).is_err());

        // Missing subdirectory is skipped safely (keeps /work read-only).
        let missing = build_work_mounts(&root, true, &["code/new_dir".into()]).unwrap();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].0, "--ro-bind");

        // Regular file scope binds only that file.
        let file = root.join("code/only.txt");
        fs::write(&file, "ok").unwrap();
        let file_mount = build_work_mounts(&root, true, &["code/only.txt".into()]).unwrap();
        assert_eq!(file_mount.len(), 2);
        assert_eq!(file_mount[1].0, "--bind");
        assert_eq!(file_mount[1].1, file.canonicalize().unwrap());
        assert_eq!(file_mount[1].2, PathBuf::from("/work/code/only.txt"));
    }
}
