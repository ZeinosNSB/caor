use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};

use caor::protocol::{MAX_COMMAND, read_line};
use caor::service;
use caor_runtime::hc::ObserverConfig;

fn main() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(io::stderr)
        .try_init();
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [mode] if mode == "mcp-canary" => service::mcp_canary(false),
        [mode] if mode == "mcp-scoped-result" => service::mcp_canary(true),
        [mode, ops] if mode == "mcp-scoped" => {
            service::mcp_scoped(ops.to_str().unwrap_or_default())
        }
        [mode, name, rest @ ..] if mode == "provider-preflight" && rest.len() <= 1 => {
            let report = service::provider_preflight(
                name.to_str().unwrap_or_default(),
                rest.first().map(Path::new),
            )?;
            serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
            writeln!(io::stdout().lock())?;
            Ok(())
        }
        [mode] if mode == "doctor" => {
            let report = service::doctor(None)?;
            serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
            writeln!(io::stdout().lock())?;
            Ok(())
        }
        [mode, state] if mode == "doctor" => {
            let report = service::doctor(Some(Path::new(state)))?;
            serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
            writeln!(io::stdout().lock())?;
            Ok(())
        }
        [mode, state, dest] if mode == "backup" => {
            let report = service::backup(Path::new(state), Path::new(dest))?;
            serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
            writeln!(io::stdout().lock())?;
            Ok(())
        }
        [mode, state, dest] if mode == "backup-bundle" => {
            println!(
                "{}",
                service::backup_bundle(Path::new(state), Path::new(dest))?
            );
            Ok(())
        }
        [mode, bundle] if mode == "backup-verify" => {
            println!("{}", service::verify_bundle(Path::new(bundle))?);
            Ok(())
        }
        [mode, bundle, state] if mode == "restore-bundle" => {
            println!(
                "{}",
                service::restore_bundle(Path::new(bundle), Path::new(state))?
            );
            Ok(())
        }
        [mode, state] if mode == "storage-status" || mode == "storage-checkpoint" => {
            let report = if mode == "storage-status" {
                service::storage_status(Path::new(state))?
            } else {
                service::storage_checkpoint(Path::new(state))?
            };
            println!("{report}");
            Ok(())
        }
        [mode, state, current, retired, action, keep] if mode == "storage-prune-history" => {
            let argument = |s: &std::ffi::OsStr| -> Result<String> {
                Ok(s.to_str()
                    .ok_or_else(|| anyhow::anyhow!("expected UTF-8 storage argument"))?
                    .to_owned())
            };
            let apply = match action.to_str() {
                Some("dry-run") => false,
                Some("apply") => true,
                _ => bail!("expected dry-run or apply"),
            };
            println!(
                "{}",
                service::storage_prune_history(
                    Path::new(state),
                    &argument(current)?,
                    &argument(retired)?,
                    argument(keep)?.parse()?,
                    apply
                )?
            );
            Ok(())
        }
        [mode, state, generation, action, argument]
            if mode == "storage-prune" || mode == "storage-retire-driver" =>
        {
            let generation = generation
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("expected generation"))?;
            let apply = match action.to_str() {
                Some("dry-run") => false,
                Some("apply") => true,
                _ => bail!("expected dry-run or apply"),
            };
            let argument = argument
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("expected argument"))?;
            let report = if mode == "storage-prune" {
                service::storage_prune(Path::new(state), generation, argument.parse()?, apply)?
            } else {
                service::storage_retire_driver(Path::new(state), generation, argument, apply)?
            };
            println!("{report}");
            Ok(())
        }
        [mode, home] if mode == "storage-app-drafts" => {
            println!("{}", service::storage_app_drafts(Path::new(home))?);
            Ok(())
        }
        [mode, state, generation, arg]
            if mode == "storage-budget" || mode == "storage-disk-floor" =>
        {
            let generation = generation
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("expected generation"))?;
            let arg = arg
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("expected byte budget or off"))?;
            let bytes = if arg == "off" {
                None
            } else {
                Some(arg.parse()?)
            };
            let report = if mode == "storage-budget" {
                service::storage_budget(Path::new(state), generation, bytes)?
            } else {
                service::storage_disk_floor(Path::new(state), generation, bytes)?
            };
            println!("{report}");
            Ok(())
        }
        [mode, state] if mode == "recovery-inspect" => {
            let report = service::recovery_inspect(Path::new(state))?;
            println!("{report}");
            Ok(())
        }
        [mode, state, generation, reason] if mode == "recovery-release" => {
            let report = service::recovery_release(
                Path::new(state),
                generation
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("expected generation"))?,
                reason
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("expected review reason"))?,
            )?;
            println!("{report}");
            Ok(())
        }
        [mode, backup_file, state] if mode == "restore" => {
            let report = service::restore(Path::new(backup_file), Path::new(state))?;
            serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
            writeln!(io::stdout().lock())?;
            Ok(())
        }
        [mode, state] if mode == "serve" => service::serve(Path::new(state), None),
        [mode, state, app] if mode == "serve" => {
            service::serve(Path::new(state), Some((Path::new(app), None)))
        }
        [mode, state] if mode == "serve-scoped" => service::serve_scoped(Path::new(state), None),
        [mode, state, app] if mode == "serve-scoped" => {
            service::serve_scoped(Path::new(state), Some((Path::new(app), None)))
        }
        [mode, state, omp, bun, fixture]
            if mode == "serve-omp-handoff-rehearsal" || mode == "serve-omp-handoff-authorized" =>
        {
            service::serve_omp_handoff(
                Path::new(state),
                Path::new(omp),
                Path::new(bun),
                Path::new(fixture),
                mode == "serve-omp-handoff-authorized",
            )
        }
        [mode, state, omp, bun] if mode == "serve-omp-offline" => {
            service::serve_omp_offline(Path::new(state), Path::new(omp), Path::new(bun), None)
        }
        [mode, state, omp, bun, app, config] if mode == "serve-omp-offline" => {
            service::serve_omp_offline(
                Path::new(state),
                Path::new(omp),
                Path::new(bun),
                Some((Path::new(app), ObserverConfig::load(Path::new(config))?)),
            )
        }
        [mode, state, app, config] if mode == "serve" => service::serve(
            Path::new(state),
            Some((
                Path::new(app),
                Some(ObserverConfig::load(Path::new(config))?),
            )),
        ),
        [mode, state, app, config] if mode == "serve-scoped" => service::serve_scoped(
            Path::new(state),
            Some((
                Path::new(app),
                Some(ObserverConfig::load(Path::new(config))?),
            )),
        ),
        [mode, state] if mode == "serve-ade" => service::serve_ade(Path::new(state), None, None),
        [mode, state, transport] if mode == "serve-ade-local" => {
            service::serve_ade_local(Path::new(state), Path::new(transport))
        }
        [mode, state, transport, flag, upstream]
            if mode == "serve-ade-local" && flag == "--omp-upstream-url" =>
        {
            service::serve_ade_local_pinned_omp(
                Path::new(state),
                Path::new(transport),
                upstream
                    .to_str()
                    .context("OMP upstream URL must be UTF-8")?,
            )
        }
        [mode, state, app, config] if mode == "serve-ade" => service::serve_ade(
            Path::new(state),
            None,
            Some((Path::new(app), ObserverConfig::load(Path::new(config))?)),
        ),
        [mode, state, omp, bun, app, config] if mode == "serve-ade" => service::serve_ade(
            Path::new(state),
            Some((Path::new(omp), Path::new(bun))),
            Some((Path::new(app), ObserverConfig::load(Path::new(config))?)),
        ),
        [
            mode,
            action,
            home,
            id,
            state,
            lineage,
            generation,
            limit,
            category,
            key,
        ] if mode == "app-command" && action == "queue" => service::app_review_queue(
            Path::new(home),
            id.to_str().unwrap_or_default(),
            caor::history::HistoryId {
                state_id: state.to_str().unwrap_or_default().into(),
                lineage_id: lineage.to_str().unwrap_or_default().into(),
                generation: generation.to_str().unwrap_or_default().into(),
            },
            limit.to_str().unwrap_or_default().parse()?,
            category.to_str().unwrap_or_default(),
            key.to_str().unwrap_or_default(),
        ),
        [
            mode,
            action,
            home,
            id,
            state,
            lineage,
            generation,
            operation,
        ] if mode == "app-command" && action == "inspect" => service::app_inspect_operation(
            Path::new(home),
            id.to_str().unwrap_or_default(),
            caor::history::HistoryId {
                state_id: state.to_str().unwrap_or_default().into(),
                lineage_id: lineage.to_str().unwrap_or_default().into(),
                generation: generation.to_str().unwrap_or_default().into(),
            },
            operation.to_str().unwrap_or_default(),
        ),
        [mode, action, home, id] if mode == "app-command" && action == "submit" => {
            service::app_command(Path::new(home), id.to_str().unwrap_or_default(), None)
        }
        [mode, action, home, id, state, lineage, generation]
            if mode == "app-command" && action == "status" =>
        {
            service::app_command(
                Path::new(home),
                id.to_str().unwrap_or_default(),
                Some(caor::history::HistoryId {
                    state_id: state.to_str().unwrap_or_default().into(),
                    lineage_id: lineage.to_str().unwrap_or_default().into(),
                    generation: generation.to_str().unwrap_or_default().into(),
                }),
            )
        }
        [mode, rest @ ..] if mode == "app-install" => caor::app_install::run_cli(rest),
        [mode, rest @ ..] if mode == "status" && rest.len() <= 1 => {
            let state = resolve_state_dir(rest.first().map(Path::new))?;
            call_operator(&state, "control.describe", None)
        }
        [mode, rest @ ..] if mode == "objective" && rest.len() <= 1 => {
            let state = resolve_state_dir(rest.first().map(Path::new))?;
            call_operator(&state, "objective.get", None)
        }
        [mode, goal, rest @ ..] if mode == "run" && rest.len() <= 2 => {
            let goal_text = goal.to_str().context("goal must be UTF-8")?;
            let criterion = match rest.first() {
                Some(c) => c.to_str().context("criterion must be UTF-8")?,
                None => goal_text,
            };
            let state = resolve_state_dir(rest.get(1).map(Path::new))?;
            call_operator(
                &state,
                "objective.open",
                Some(serde_json::json!({"goal": goal_text, "criterion": criterion})),
            )
        }
        [mode, op, rest @ ..] if mode == "operator" && rest.len() <= 2 => {
            let op_name = op.to_str().context("op must be UTF-8")?;
            let body = match rest.first() {
                Some(raw) => {
                    let s = raw.to_str().context("body must be UTF-8")?;
                    Some(
                        serde_json::from_str::<serde_json::Value>(s)
                            .context("body must be valid JSON")?,
                    )
                }
                None => None,
            };
            let state = resolve_state_dir(rest.get(1).map(Path::new))?;
            call_operator(&state, op_name, body)
        }
        [mode, socket] if mode == "request" => {
            let line = read_line(&mut io::stdin().lock(), MAX_COMMAND)?;
            let reply = service::call(Path::new(socket), &line)?;
            serde_json::to_writer_pretty(io::stdout().lock(), &reply)?;
            writeln!(io::stdout().lock())?;
            if reply["ok"] != true {
                std::process::exit(1);
            }
            Ok(())
        }
        _ => bail!(
            "usage: caor doctor [STATE_DIR]\n       caor status [STATE_DIR]\n       caor objective [STATE_DIR]\n       caor run GOAL [CRITERION] [STATE_DIR]\n       caor operator OP [JSON_BODY] [STATE_DIR]\n       caor app-install [--uninstall] [--home DIR] [--app-bin PATH] [--source DIR]\n       caor provider-preflight (codex | antigravity | claude | omp) [STATE_DIR]\n       caor (serve | serve-scoped) STATE_DIR [APP_HOME [OBSERVER_JSON]]\n       caor serve-ade-local STATE_DIR APP_TRANSPORT_DIR [--omp-upstream-url HTTPS_URL]\n       caor serve-omp-offline STATE_DIR OMP_EXECUTABLE BUN_EXECUTABLE [CAOR_APP_HOME OBSERVER_JSON]\n       caor request SOCKET < command.json"
        ),
    }
}

fn resolve_state_dir(explicit: Option<&Path>) -> Result<std::path::PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    let home = std::env::var_os("HOME").context("HOME is not set; pass STATE_DIR explicitly")?;
    Ok(Path::new(&home).join(".local/share/caor"))
}

fn is_owned_private_dir(path: &Path, expected_uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).is_ok_and(|m| {
        m.file_type().is_dir() && m.uid() == expected_uid && (m.mode() & 0o777) == 0o700
    })
}

fn verified_operator_socket(path: &Path, expected_uid: u32) -> Option<std::time::SystemTime> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_socket() && meta.uid() == expected_uid && (meta.mode() & 0o777) == 0o600
    {
        Some(meta.modified().unwrap_or(std::time::UNIX_EPOCH))
    } else {
        None
    }
}

fn resolve_operator_socket(state: &Path) -> Result<std::path::PathBuf> {
    let uid = caor_runtime::sys::effective_uid();
    let direct = state.join("operator.sock");
    if verified_operator_socket(&direct, uid).is_some() {
        return Ok(direct);
    }
    let mut candidates: Vec<(std::time::SystemTime, std::path::PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(state) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("channels-") {
                let chan_dir = entry.path();
                let op_dir = chan_dir.join("operator");
                if !is_owned_private_dir(&chan_dir, uid) || !is_owned_private_dir(&op_dir, uid) {
                    continue;
                }
                let sock = op_dir.join("tool.sock");
                if let Some(mtime) = verified_operator_socket(&sock, uid) {
                    candidates.push((mtime, sock));
                }
            }
        }
    }
    candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
    candidates
        .into_iter()
        .next()
        .map(|(_, path)| path)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no verified operator socket found in {}; is `caor serve` running?",
                state.display()
            )
        })
}

fn call_operator(state: &Path, op: &str, body: Option<serde_json::Value>) -> Result<()> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let mut cmd = serde_json::json!({
        "v": 1,
        "request_id": format!("cli-{ts}"),
        "op": op,
    });
    if let Some(payload) = body {
        cmd["body"] = payload;
    }
    let line = serde_json::to_string(&cmd)?;
    let sock = resolve_operator_socket(state)?;
    let reply = service::call(&sock, line.as_bytes())?;
    serde_json::to_writer_pretty(io::stdout().lock(), &reply)?;
    writeln!(io::stdout().lock())?;
    if reply["ok"] != true {
        std::process::exit(1);
    }
    Ok(())
}
