# Changelog

All notable changes to **CAOR** (Coding Agent Orchestrator Runtime) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.3] - 2026-12-25

### Fixed
- `caor serve` now automatically creates missing `STATE_DIR` and tightens owned non-symlink state directories to mode `0700` instead of failing on default `0755` directories created by `mkdir` / `install.sh`.
- `scripts/install.sh` sets `~/.local/share/caor` to mode `0700` when installing bundled assets.

### Documentation
- Rewrote `README.md` for `v0.2+` covering Linux `x86_64` & macOS Apple Silicon (`arm64`), `scripts/install.sh --with-herdr-app`, `caor app-install` / `--uninstall`, direct `caor serve ~/.local/share/caor ~/.config/herdr-app`, optional `herdr-nvim` + `:CaorFinding` integration, and complete Linux `systemd` setup steps.

## [0.2.2] - 2026-12-25

### Changed
- **Direct Herdr App connection (no `caor-app-local` required)**:
  - `caor serve STATE_DIR APP_HOME` and `caor serve-scoped STATE_DIR APP_HOME` now accept any owned, non-symlink App home not writable by group/other (such as `~/.config/herdr-app` directly) without requiring a `caor-app*` directory name or `OBSERVER_JSON`.
  - `caor app-install` is now strictly additive (never replaces layouts), installs only `mods/caor-workspace` (`place: "none"`), detects the active layout via `herdr-app status`, adds a compact `134px` toggle pill to `status-row`, and syncs `icons/` to the mod root.
- **`caor doctor` live CLI discovery & catalog cleanup**:
  - Removed all hardcoded legacy `omp/19.8.0` / `omp-19.8.0-rpc-v1` / `providers/omp.ts` / `--mode rpc` metadata.
  - Ordered providers `codex` -> `antigravity` -> `claude` -> `omp` and added live `agent_clis` probing (`codex`, `agy`, `claude`, `omp`).

### Fixed
- Synced `mods/caor-workspace/icons/` during `caor app-install` so all SVG icons render in Herdr App.
- Added visible loading state and actionable disconnect feedback to the **Check connection** button in `caor-workspace`.

## [0.2.1] - 2026-12-25

### Added
- **Cross-platform Herdr App self-installer (`caor app-install [--uninstall]`)**:
  - Auto-discovers `HERDR_APP_HOME` and `herdr-app` on Linux and macOS, enforces exclusive `File::lock()` and `.caor-owned` ownership checks, stages and validates (`herdr-app check`) both `mods/caor` and `mods/caor-workspace` before atomically switching `main.js` pointers (`gen/<stamp>/` + `.main.js.prev`), and pins `operator-bridge-binary` (`0o600`).
  - Supports surgical, reversible layout patching (`--layout patch`, default) that inserts a `caor-workspace` launcher into `status-row` without conflicting with `herdr-nvim` or custom mods, plus `--layout full` and clean `--uninstall`.
- **`scripts/install.sh --with-herdr-app`**: extracts `mods/`, `layouts/`, `themes/`, and `integrations/` to `~/.local/share/caor/dist` (for both release and `--from-source` installs) and optionally runs `caor app-install` in one command.

### Security
- Hardened `caor app-install` against layout path traversal and symlink-following across `layouts/`, `mods/`, and `gen/` directories.
- Hardened `scripts/install.sh` with Bash 3.2 (macOS) `set -u` array safety, strict `VERSION` validation, and exact `awk` SHA256 filename matching.

## [0.2.0] - 2026-12-25

### Added
- **Native macOS Apple Silicon (`aarch64-apple-darwin`) support**:
  - `HostUnsandboxedMacOsV1` isolation policy + unified `LaunchBuilder` seam in `caor-runtime`.
  - macOS `close_range` fallback (`F_SETFD`/`FD_CLOEXEC`), `setsid()` + process-group (`-pgid`) teardown for provider runs and verifiers, `renameatx_np(..., RENAME_EXCL)` for atomic bundle publish, and `macos-arm64` CI/Release build targets + `scripts/install.sh` support (`Darwin:arm64` + `shasum -a 256`).
- **Standalone Herdr-free CLI commands**: `caor status`, `caor objective`, `caor run GOAL [CRITERION]`, and `caor operator OP [JSON_BODY]` with verified same-UID `0o600` socket discovery.
- **Agent Activity Inspector (SQLite Schema v2)**:
  - Additive v1 -> v2 migration adding `attempt_activity` (capped at 2000 rows/attempt with bounded `storage::maintenance::prune`).
  - Three-tier evidence model (`observed` from `WorkerBroker` + all 4 providers, opt-in `inferred` via `O_NOFOLLOW` + `memchr` session log miner, `verified` via sanitized `git diff --numstat` with `reverted` detection).
  - IPC `activity.list` and Herdr App `Activity > Agent files` view.
- **Structured Inline Code Review Findings**:
  - First-class `review_finding` & `review_finding_event` SQLite tables anchored to `(task_id, attempt_id, task_rev, candidate_oid, file_path, line_start..line_end)`.
  - Automatic extraction from Reviewer structured reports, `git diff -U0` line-drift remapping, stale-candidate detection, and durable inbox dispatch (`finding.create`, `finding.list`, `finding.resolve`, `finding.send_to_agent`) without terminal prompt injection.
- **Optional `herdr-nvim` External Integration & Thin Neovim Lua Bridge**:
  - `mods/caor-workspace/editor-bridge.js` opens files at `file:line:col` via `<appHome>/mods/herdr-nvim/bin/herdr-nvim open` on the controller device with graceful fallback to `file-editor`.
  - Thin Neovim plugin (`integrations/neovim/lua/caor/init.lua`) exposing `:CaorFinding` and `:CaorSendFindings` over Operator IPC.

### Fixed
- Fixed `omp --version` probe inside Linux `bwrap` by mounting the Bun `node_modules` ancestor directory and invoking `cli.js` directly (4/4 CLIs report `observed` versions).
- Fixed `supervise_multi` guard to start when `claude` is the sole configured provider, removed `p.provider='omp'` hardcode in `verification::check_review`, added `claude` to `mods/caor-workspace/surfaces.js`, and fixed remote `{ on: transportMachine() }` propagation in `mods/caor-workspace/main.js`.
- Fixed `recovery::identify` and v2 projection queries to safely handle unmigrated v1 databases in `restore-quarantine`.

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
