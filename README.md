# CAOR — Coding Agent Orchestrator Runtime

[![Release](https://img.shields.io/github/v/release/ZeinosNSB/caor)](https://github.com/ZeinosNSB/caor/releases)
[![CI](https://img.shields.io/github/actions/workflow/status/ZeinosNSB/caor/ci.yml?branch=main&label=CI)](https://github.com/ZeinosNSB/caor/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

**CAOR** (`caor`) is a local SQLite-backed orchestrator for **Linux (`x86_64`)** and **macOS Apple Silicon (`arm64`)** that coordinates coding agents (`codex`, `antigravity`, `claude`, `omp`) with durable task state, scoped MCP tools, structured inline code review, and isolated Git worktree verification.

## Prerequisites

- **OS**:
  - **Linux (`x86_64`)**: `git` and `bubblewrap` (`bwrap`) for sandboxed runs (`bwrap-linux-host-tools-v2`).
  - **macOS Apple Silicon (`arm64`)**: `git` (`host-unsandboxed-macos-v1`).
- **Agent CLI**: At least one of `codex`, `agy` (`antigravity`), `claude`, or `omp` installed and signed in.

*(No Rust toolchain is required when installing a release binary.)*

## Quick Start (3 Steps)

### 1. Install `caor`

CLI only (headless / server):

```bash
curl -fsSL https://raw.githubusercontent.com/ZeinosNSB/caor/main/scripts/install.sh | bash
source ~/.bashrc   # or ~/.zshrc, or open a new terminal
```

CLI + Herdr App workspace mod in one step:

```bash
curl -fsSL https://raw.githubusercontent.com/ZeinosNSB/caor/main/scripts/install.sh | bash -s -- --with-herdr-app
```

Pin a specific release with `CAOR_VERSION=v0.2.2`. Pass `--no-path` (`bash -s -- --no-path`) to skip editing shell profile files.

### 2. Check your environment

```bash
caor doctor
```

`caor doctor` probes your installed agent CLIs (`codex`, `agy`, `claude`, `omp`), `git`, `bwrap`, and Herdr tools. To inspect one provider in detail:

```bash
caor provider-preflight codex        # or: antigravity | claude | omp
```

### 3. Start the daemon & run an objective

Standalone (CLI only):

```bash
caor serve ~/.local/share/caor
```

Connected to **Herdr App** (publishes live state directly to `~/.config/herdr-app`):

```bash
caor serve ~/.local/share/caor ~/.config/herdr-app
```

From another terminal (no JSON files needed):

```bash
caor status
caor run "Fix failing tests" "All unit tests pass"
caor objective
```

## Optional: Herdr App Integration

`caor app-install` adds the `caor-workspace` modal overlay and a compact **CAOR** toggle button to the `status-row` of your **current active Herdr layout** — it never replaces your layout and coexists cleanly with `herdr-nvim` and custom mods.

```bash
# Install (or upgrade) the Herdr App mod
caor app-install

# Uninstall the mod and cleanly remove the status-row button
caor app-install --uninstall
```

Then start the daemon pointing at your Herdr App home:

```bash
caor serve ~/.local/share/caor ~/.config/herdr-app
```

### Optional: Neovim Integration (`herdr-nvim` + `:CaorFinding`)

- **Open files from CAOR Workspace in Neovim**: If [`herdr-nvim`](https://github.com/ChmaraX/herdr-nvim) is installed in Herdr App, clicking **Neovim ↗** on any file in **Activity > Agent files**, **Inbox** findings, or **Delivery** diffs opens `file:line:col` directly in your Neovim sidebar. Without `herdr-nvim`, CAOR falls back gracefully to Herdr's built-in `file-editor`.
- **Send structured findings from Neovim to CAOR**: Add `integrations/neovim` (installed under `~/.local/share/caor/dist/integrations/neovim`) to your Neovim `runtimepath` to use `:CaorFinding` and `:CaorSendFindings` over CAOR Operator IPC (no terminal prompt injection).

### Remote Herdr UI (macOS -> Linux)

To control a Linux `caor` daemon from Herdr App on macOS over `herdr-core`:

1. Run `caor app-install` on macOS.
2. Connect Herdr App on macOS to your Linux host.
3. Create `~/.config/herdr-app/caor-remote.json` on macOS:

```json
{
  "machine": "<linux-machine-name-in-herdr>",
  "remote_app_home": "/home/<linux-user>/.config/herdr-app"
}
```

Optionally add `"binary": "/home/<linux-user>/.local/bin/caor"` to override the remote bridge binary path.

## Supported Agents

Default routing priority: `codex` -> `antigravity` -> `claude` -> `omp`.

| Provider | CLI | Transport |
| --- | --- | --- |
| `codex` | `codex` | `app-server` + scoped MCP stdio bridge |
| `antigravity` | `agy` | ACP (`agy acp --stdio`) + scoped MCP stdio bridge |
| `claude` | `claude` | `stream-json` + `--strict-mcp-config` |
| `omp` | `omp` | ACP (`omp --mode acp`) + scoped MCP stdio bridge |

When `model` is omitted in runtime config, each CLI uses its own active default model.

## Background Service (Linux `systemd`)

To run `caor` as a persistent user service on Linux, install the unit file first:

```bash
mkdir -p ~/.config/systemd/user
cp ~/.local/share/caor/dist/packaging/systemd/caor.service ~/.config/systemd/user/ 2>/dev/null || \
  curl -fsSL https://raw.githubusercontent.com/ZeinosNSB/caor/main/packaging/systemd/caor.service -o ~/.config/systemd/user/caor.service
systemctl --user daemon-reload
systemctl --user enable --now caor.service
```

## Uninstall

```bash
# Optional: remove Herdr App mod and restore your layout first
caor app-install --uninstall

# Remove the caor binary and PATH entry
curl -fsSL https://raw.githubusercontent.com/ZeinosNSB/caor/main/scripts/uninstall.sh | bash
```

If you installed `caor.service`, stop and disable it with:

```bash
systemctl --user disable --now caor.service
rm -f ~/.config/systemd/user/caor.service
```

<details>
<summary><strong>Advanced CLI Reference & Build from Source</strong></summary>

### CLI Usage

```text
caor doctor [STATE_DIR]
caor status [STATE_DIR]
caor objective [STATE_DIR]
caor run GOAL [CRITERION] [STATE_DIR]
caor operator OP [JSON_BODY] [STATE_DIR]
caor app-install [--uninstall] [--home DIR] [--app-bin PATH] [--source DIR]
caor provider-preflight (codex | antigravity | claude | omp) [STATE_DIR]
caor (serve | serve-scoped) STATE_DIR [APP_HOME [OBSERVER_JSON]]
caor request SOCKET < command.json
```

### Build from Source

Requires Rust `1.89+` (Edition 2024):

```bash
./scripts/install.sh --from-source
# or with Herdr App mod:
./scripts/install.sh --from-source --with-herdr-app
```

### Releases

Tagged releases (`v*`) are built automatically via [`.github/workflows/release.yml`](.github/workflows/release.yml) and publish:

- `caor-<tag>-linux-x86_64.tar.gz`
- `caor-<tag>-macos-arm64.tar.gz`
- `SHA256SUMS.txt`

See [CHANGELOG.md](CHANGELOG.md) for release notes.

</details>

## Contributing & Security

- Contributions: [CONTRIBUTING.md](CONTRIBUTING.md)
- Security reports: [SECURITY.md](SECURITY.md)

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.
