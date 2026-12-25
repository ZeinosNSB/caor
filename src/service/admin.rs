use super::*;

fn display_config_id(id: &str) -> Option<&str> {
    (!id.is_empty()
        && id.len() <= 96
        && !id.contains("//")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b)))
    .then_some(id)
}

pub(super) fn loaded_provider_view(
    omp: Option<&omp::Config>,
    codex: Option<&codex::Config>,
    agy: Option<&antigravity::Config>,
    claude: Option<&claude::Config>,
) -> Value {
    let omp_view = omp.map(|cfg| {
        let Some(spec) = cfg.runtime_spec() else {
            return json!({"mode":"offline_rpc", "auto_dispatch":cfg.auto_dispatch});
        };
        let relay = spec.mock_relay_socket.is_none().then(|| {
            json!({"per_run":spec.max_requests_per_run, "total":spec.max_requests_total,
                "request_timeout_secs":spec.request_timeout_secs, "max_output_tokens":spec.max_output_tokens})
        });
        json!({"mode":spec.mode, "operator_worker_launch":true, "route":display_config_id(&spec.route), "model":spec.model.as_deref().and_then(display_config_id),
            "upstream_model":spec.upstream_model().ok(), "context_window":spec.context_window,
            "relay":relay, "fixture_relay":spec.mock_relay_socket.is_some(),
            "session_timeout_secs":spec.session_timeout_secs, "auto_dispatch":cfg.auto_dispatch})
    });
    let codex_view = codex.map(|cfg| {
        let spec = &cfg.spec;
        json!({"mode":spec.mode.as_str(), "operator_worker_launch":true, "model":spec.model.as_deref().and_then(display_config_id),
            "provider_model_selection":spec.model.is_none(),
            "reasoning_effort":display_config_id(&spec.reasoning_effort),
            "turn_limit":spec.max_turns, "turn_timeout_secs":spec.turn_timeout_secs,
            "invocation_timeout_secs":(spec.mode == codex::Mode::TrustedNative).then_some(spec.invocation_timeout_secs)})
    });
    let agy_view = agy.map(|cfg| {
        let spec = &cfg.spec;
        // The ACP session uses native model selection. The optional runtime
        // config hints are not sent as a model or reasoning override.
        json!({"mode":spec.mode, "operator_worker_launch":true, "provider_model_selection":true,
            "turn_limit":spec.max_turns, "turn_timeout_secs":spec.turn_timeout_secs})
    });
    let claude_view = claude.map(|cfg| {
        let spec = &cfg.spec;
        json!({"mode":spec.mode.as_str(), "operator_worker_launch":true, "model":spec.model.as_deref().and_then(display_config_id),
            "provider_model_selection":spec.model.is_none(),
            "turn_limit":spec.max_turns, "turn_timeout_secs":spec.turn_timeout_secs,
            "invocation_timeout_secs":(spec.mode == claude::Mode::TrustedNative).then_some(spec.invocation_timeout_secs)})
    });
    json!({
        "omp":{"reference_version":OMP_REFERENCE_VERSION, "config":omp_view},
        "codex":{"reference_version":CODEX_REFERENCE_VERSION, "config":codex_view},
        "antigravity":{"reference_version":ANTIGRAVITY_REFERENCE_VERSION, "config":agy_view},
        "claude":{"reference_version":caor_engine::provider_catalog::CLAUDE_REFERENCE_VERSION, "config":claude_view},
    })
}

pub(super) fn publish(
    app_home: &Path,
    engine: &Engine,
    observation: Observation,
    status: WatchStatus,
    epoch: &str,
    provider_runtime: &Value,
    state: &Path,
) -> Result<()> {
    let mut view = engine.projection()?;
    let now = now_ms()?;
    view["schema"] = json!(1);
    view["operator_bridge"] = json!(1);
    view["publisher_epoch"] = json!(epoch);
    view["restore_quarantined"] = json!(engine.restore_quarantined());
    view["operator_ingress_held"] = json!(app_home.join("operator-spool.processing").try_exists()?);
    view["expires_at_ms"] = json!(now + 4000);
    view["runtime"] = serde_json::to_value(observation)?;
    view["runtime_watch"] = serde_json::to_value(status)?;
    let mut provider_runtime = provider_runtime.clone();
    if let Some(relay) = provider_runtime.pointer_mut("/omp/config/relay")
        && let (Some(total), Some(per_run)) = (relay["total"].as_u64(), relay["per_run"].as_u64())
    {
        relay["ledger"] = crate::relay_budget::relay_ledger(state, total, per_run);
    }
    view["provider_runtime"] = provider_runtime;
    view["typesafe_judgment"] =
        crate::judgment::status_from_state(state, engine.judgment_provider.is_some());
    view["objective_open"] = json!(view["objective"].is_object());
    let mut file = tempfile::NamedTempFile::new_in(app_home)?;
    serde_json::to_writer(file.as_file_mut(), &view)?;
    file.persist(app_home.join("caor-projection.json"))?;
    Ok(())
}

fn tool_version(bin: &str, arg: &str) -> Value {
    match std::process::Command::new(bin).arg(arg).output() {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            json!({"available": true, "version": text})
        }
        Ok(out) => json!({"available": false, "exit_code": out.status.code()}),
        Err(err) => json!({"available": false, "error": err.to_string()}),
    }
}

pub fn doctor(state: Option<&Path>) -> Result<Value> {
    let db_report = if let Some(dir) = state {
        let db_path = dir.join("engine.sqlite3");
        if db_path.exists() {
            let conn = rusqlite::Connection::open(&db_path)?;
            let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
            let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            let size_bytes = fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
            json!({
                "exists": true,
                "path": db_path,
                "quick_check": check,
                "schema_version": version,
                "size_bytes": size_bytes,
            })
        } else {
            json!({"exists": false, "path": db_path})
        }
    } else {
        json!(null)
    };
    let runtime_summary = state
        .map(|dir| {
            let Ok(cfg) = load_runtime_config(Some(dir), None) else {
                return json!({"configuration_status":"unreadable_or_invalid",
                    "omp_configured":false, "codex_configured":false, "antigravity_configured":false, "claude_configured":false});
            };
            let invalid = [
                cfg.omp.as_ref().filter(|spec| omp::Config::from_runtime((*spec).clone()).is_err()).map(|_| "omp"),
                cfg.codex.as_ref().filter(|spec| codex::Config::from_runtime((*spec).clone()).is_err()).map(|_| "codex"),
                cfg.antigravity.as_ref().filter(|spec| antigravity::Config::from_runtime((*spec).clone()).is_err()).map(|_| "antigravity"),
                cfg.claude.as_ref().filter(|spec| claude::Config::from_runtime((*spec).clone()).is_err()).map(|_| "claude"),
            ].into_iter().flatten().collect::<Vec<_>>();
            let omp_json = cfg.omp.map(|spec| {
                json!({
                    "omp_configured": true,
                    "mode": spec.mode,
                    "route": display_config_id(&spec.route),
                    "model": spec.model.as_deref().and_then(display_config_id),
                    "upstream_model": spec.upstream_model().ok(),
                    "context_window": spec.context_window,
                    "max_requests_per_run": spec.max_requests_per_run,
                    "max_requests_total": spec.max_requests_total,
                    "request_timeout_secs": spec.request_timeout_secs,
                    "session_timeout_secs": spec.session_timeout_secs,
                    "max_output_tokens": spec.max_output_tokens,
                    "models_yml_configured": spec.models_yml.is_some(),
                })
            });
            let mut base = omp_json.unwrap_or_else(|| json!({"omp_configured": false}));
            base["codex_configured"] = json!(cfg.codex.is_some());
            base["codex_mode"] = json!(cfg.codex.as_ref().map(|c| c.mode.as_str()));
            base["antigravity_configured"] = json!(cfg.antigravity.is_some());
            base["claude_configured"] = json!(cfg.claude.is_some());
            base["claude_mode"] = json!(cfg.claude.as_ref().map(|c| c.mode.as_str()));
            base["configuration_status"] = json!(if invalid.is_empty() { "valid" } else { "invalid_provider_settings" });
            base["invalid_providers"] = json!(invalid);
            base
        })
        .unwrap_or_else(|| json!({"omp_configured": false, "codex_configured": false, "antigravity_configured": false, "claude_configured": false}));
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        "isolation_policy": caor_runtime::process::current_policy().as_str(),
        "tools": {
            "hc": tool_version("/usr/bin/hc", "--version"),
            "herdr_app": tool_version("/usr/bin/herdr-app", "--version"),
            "git": tool_version("git", "--version"),
            "bwrap": if cfg!(target_os = "linux") {
                tool_version("bwrap", "--version")
            } else {
                json!({"status": "not_required", "reason": "host-unsandboxed-macos-v1"})
            },
            "bun": tool_version("bun", "--version"),
        },
        "agent_clis": {
            "codex": tool_version("codex", "--version"),
            "antigravity": tool_version("agy", "--version"),
            "claude": tool_version("claude", "--version"),
            "omp": tool_version("omp", "--version"),
        },
        "database": db_report,
        "runtime": runtime_summary,
        "providers": crate::provider_catalog::discover()["providers"],
    }))
}

pub fn backup(state: &Path, dest: &Path) -> Result<Value> {
    let state = private_dir(state)?;
    let db_path = state.join("engine.sqlite3");
    ensure!(
        db_path.is_file(),
        "database does not exist at {}",
        db_path.display()
    );
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let _lock = crate::maintenance::lock(&state)?;
    let src = crate::maintenance::open_database(&state, false)?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let snapshot = tempfile::NamedTempFile::new_in(parent)?;
    crate::recovery::snapshot(&src, &snapshot)?;
    let verify = rusqlite::Connection::open_with_flags(
        snapshot.path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let check: String = verify.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    let version: i64 = verify.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    ensure!(check == "ok", "backup integrity check failed: {check}");
    drop(verify);
    snapshot.persist_noclobber(dest)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(json!({
        "ok": true,
        "backup_path": dest,
        "scope": "database_only",
        "schema_version": version,
        "quick_check": check,
        "bytes": fs::metadata(dest)?.len(),
    }))
}

pub fn backup_bundle(state: &Path, dest: &Path) -> Result<Value> {
    crate::backup_bundle::create(&private_dir(state)?, dest)
}

pub fn verify_bundle(bundle: &Path) -> Result<Value> {
    crate::backup_bundle::verify(bundle)
}

pub fn restore_bundle(bundle: &Path, state: &Path) -> Result<Value> {
    recovery_control(state, |root| crate::backup_bundle::restore(bundle, root))
}

pub fn storage_status(state: &Path) -> Result<Value> {
    let state = private_dir(state)?;
    let mut db = crate::maintenance::open_database(&state, false)?;
    let snapshot = db.transaction()?;
    let mut report = crate::maintenance::status(&snapshot, &state)?;
    snapshot.commit()?;
    report["filesystem_inventory"] = crate::maintenance::inventory(&state)?;
    Ok(report)
}

pub fn storage_prune(state: &Path, generation: &str, keep: i64, apply: bool) -> Result<Value> {
    crate::maintenance::prune(&private_dir(state)?, generation, None, keep, apply)
}

pub fn storage_prune_history(
    state: &Path,
    current: &str,
    retired: &str,
    keep: i64,
    apply: bool,
) -> Result<Value> {
    crate::maintenance::prune(&private_dir(state)?, current, Some(retired), keep, apply)
}

pub fn storage_checkpoint(state: &Path) -> Result<Value> {
    crate::maintenance::checkpoint(&private_dir(state)?)
}

pub fn storage_budget(state: &Path, generation: &str, bytes: Option<i64>) -> Result<Value> {
    crate::maintenance::set_budget(&private_dir(state)?, generation, bytes, false)
}

pub fn storage_disk_floor(state: &Path, generation: &str, bytes: Option<i64>) -> Result<Value> {
    crate::maintenance::set_budget(&private_dir(state)?, generation, bytes, true)
}

pub fn storage_app_drafts(home: &Path) -> Result<Value> {
    let home = super::owned_app_dir(home)?;
    Ok(
        json!({"bridge":crate::maintenance::entries(&home,Some("operator-bridge-draft-"))?,
        "legacy":crate::maintenance::entries(&home,Some("operator-draft-"))?}),
    )
}

pub fn storage_retire_driver(
    state: &Path,
    generation: &str,
    id: &str,
    apply: bool,
) -> Result<Value> {
    crate::maintenance::retire_driver(&private_dir(state)?, generation, id, apply)
}

fn recovery_lock(state: &Path) -> Result<fs::File> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(state.join("service.lock"))?;
    lock.try_lock()
        .context("stop the daemon before recovery control")?;
    Ok(lock)
}

fn recovery_control(state: &Path, action: impl FnOnce(&Path) -> Result<Value>) -> Result<Value> {
    let state = private_dir(state)?;
    let lock = recovery_lock(&state)?;
    let _maintenance = crate::maintenance::lock(&state)?;
    let result = action(&state);
    // A concurrent fork may transiently hold a copy of this CLOEXEC file
    // description before exec. Explicit unlock makes completion the boundary.
    lock.unlock()?;
    result
}

pub fn restore(backup_path: &Path, state: &Path) -> Result<Value> {
    recovery_control(state, |root| crate::recovery::install(root, backup_path))
}

pub fn recovery_inspect(state: &Path) -> Result<Value> {
    recovery_control(state, |root| {
        crate::recovery::resume_install(root)?;
        crate::recovery::inventory(root)
    })
}

pub fn recovery_release(state: &Path, generation: &str, reason: &str) -> Result<Value> {
    recovery_control(state, |root| {
        crate::recovery::resume_install(root)?;
        crate::recovery::release(root, generation, reason)
    })
}

pub fn app_command(
    home: &Path,
    id: &str,
    original: Option<crate::history::HistoryId>,
) -> Result<()> {
    use crate::app_bridge::Action;
    crate::app_bridge::run(home, id, original.map_or(Action::Submit, Action::Status))
}

pub fn app_inspect_operation(
    home: &Path,
    id: &str,
    history: crate::history::HistoryId,
    operation: &str,
) -> Result<()> {
    ensure!(
        [
            history.state_id.as_str(),
            &history.lineage_id,
            &history.generation,
            operation
        ]
        .iter()
        .all(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())),
        "invalid inspection arguments"
    );
    crate::app_bridge::run(
        home,
        id,
        crate::app_bridge::Action::Inspect(history, operation.into()),
    )
}

pub fn app_review_queue(
    home: &Path,
    id: &str,
    history: crate::history::HistoryId,
    limit: u8,
    category: &str,
    key: &str,
) -> Result<()> {
    ensure!(
        [&history.state_id, &history.lineage_id, &history.generation]
            .iter()
            .all(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            && (1..=40).contains(&limit)
            && category.len() <= 16
            && key.len() <= 32,
        "invalid review queue arguments"
    );
    let cursor = if (category, key) == ("-", "-") {
        None
    } else {
        Some(crate::protocol::ReviewCursor {
            history: history.clone(),
            category: category.into(),
            id: key.into(),
        })
    };
    crate::app_bridge::run(
        home,
        id,
        crate::app_bridge::Action::Queue {
            history,
            limit,
            cursor,
        },
    )
}
