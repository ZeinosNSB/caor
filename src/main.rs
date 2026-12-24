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
        [mode, host_net] if mode == "managed-omp-driver" => {
            service::managed_omp_driver(Path::new(host_net))
        }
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
        [mode, state] if mode == "serve-scoped" => service::serve_scoped(Path::new(state), None),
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
            Some((Path::new(app), ObserverConfig::load(Path::new(config))?)),
        ),
        [mode, state, app, config] if mode == "serve-scoped" => service::serve_scoped(
            Path::new(state),
            Some((Path::new(app), ObserverConfig::load(Path::new(config))?)),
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
            "usage: caor (serve | serve-scoped) STATE_DIR [CAOR_APP_HOME OBSERVER_JSON]\n       caor serve-ade-local STATE_DIR APP_TRANSPORT_DIR [--omp-upstream-url HTTPS_URL]\n       caor serve-omp-offline STATE_DIR OMP_EXECUTABLE BUN_EXECUTABLE [CAOR_APP_HOME OBSERVER_JSON]\n       caor provider-preflight (codex | antigravity | claude) [STATE_DIR]\n       caor request SOCKET < command.json"
        ),
    }
}
