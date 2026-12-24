# Changelog

All notable changes to **CAOR** (Coding Agent Orchestrator Runtime) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.2] - 2026-12-24

### Added
- **Claude Code provider** (`claude`): full adapter wiring (`RuntimeClaudeSpec`, `ClaudeMode`, `crates/caor-providers/src/claude.rs`), schema support, and `provider-preflight claude`. Verified against Claude Code `2.1.339` (`--input-format text`, `--no-session-persistence`, `stream-json` `init.mcp_servers` connection detection, and `assistant.message.model` reporting).
- **Remote Herdr support in `mods/caor`**: optional `~/.config/herdr-app/caor-remote.json` routes `readTextFile`, `exec`, draft writes, and `pane.focus` through `herdr-core` (`{ on: machine }`) so a Mac client can control a Linux CAOR daemon.
- **Standard ACP transport for OMP**: added `omp --mode acp` adapter with the shared `caor mcp-scoped` bridge and `WorkerBroker`, matching `antigravity`, `claude`, and `codex`.
- **`provider-preflight omp`** and `bound_scope()` grant/attempt liveness checks on `claude` and `omp`.

### Changed
- **Provider priority order**: updated default dispatch routing order to `["codex", "antigravity", "claude", "omp"]`.
- **OMP default mode**: switched `RuntimeOmpSpec` default `mode` from `managed_offline` to `native` (ACP + `mcp-scoped`, no Bun relay required).
- **Supervisor parity**: aligned `antigravity.rs` to the full 19 `SUPERVISOR_OPS` (`task.fan_out`, `task.depend`, `task.revise`, `task.follow_up`, `group.status`, `delegation.get`, `git.delivery_status`), matching `codex`, `claude`, and `omp`.
- **Claude sandbox support**: read-only bind-mount `/opt/claude-code` when present so wrapper-based installs (e.g. `/usr/sbin/claude`) run inside `bwrap`.
- **Environment variable rename**: renamed all `ORCH_*` environment variables to `CAOR_*`.
- **Naming cleanup**:
  - `p1-projection.json` -> `caor-projection.json`
  - `p1-app*` / `ade-app*` -> `caor-app*` / `caor-app-local`
  - Removed legacy `e1_*` and `p3_*` tool name prefixes
  - Renamed provider temp dir prefixes from `*-ade-*` to `*-caor-*`
  - Updated CLI usage text (`P1_APP_HOME` -> `CAOR_APP_HOME`, added `claude` and `omp` to `provider-preflight`)
- Consolidated `crates/caor-providers/src/omp/{mod,session}.rs` and `omp_acp.rs` into a single `crates/caor-providers/src/omp.rs`.

### Removed
- Removed legacy OMP Bun relay and embedded TypeScript extensions (`providers/omp.ts`, `providers/omp_engine_extension.ts`, `providers/omp_relay.ts`, `providers/omp-offline-probe.ts`), `crates/caor-providers/src/omp_driver.rs`, `crates/caor-providers/src/omp/session.rs`, and the hidden `managed-omp-driver` subcommand.
- Removed the remaining `"9router"` fallback route from OMP configuration.

## [0.1.1] - 2026-12-24

### Changed
- Made `model` optional for `codex` and `omp` runtimes so CLIs automatically use their active model when omitted.
- Removed hardcoded `9router` / default model assumptions and prioritized `codex` and `antigravity` while keeping `omp` usable for both worker and supervisor roles.
- Renamed `activation_backend` value from `omp_offline` to `native`.

## [0.1.0] - 2026-12-24

### Added
- Initial public release of the CAOR 6-crate Rust workspace (`caor`, `caor-engine`, `caor-protocol`, `caor-providers`, `caor-runtime`, `caor-verify-runner`).
- Production CLI-only `scripts/install.sh` and `scripts/uninstall.sh` with SHA256 verification and idempotent `PATH` management.
- GitHub Actions release workflow building Linux `x86_64` tarballs and `SHA256SUMS.txt`.
- Herdr `caor` mod, layout, themes, and systemd unit file.
