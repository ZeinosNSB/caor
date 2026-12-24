# CAOR — Coding Agent Orchestrator Runtime

[![Release](https://img.shields.io/github/v/release/ZeinosNSB/caor)](https://github.com/ZeinosNSB/caor/releases)
[![CI](https://github.com/ZeinosNSB/caor/actions/workflows/ci.yml/badge.svg)](https://github.com/ZeinosNSB/caor/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

**CAOR** (`caor`) is a local orchestrator for Linux that lets coding agents (`codex`, `antigravity`, `claude`, `omp`) collaborate on a repository safely, with durable task history and sandboxed verification.

## Prerequisites

- **OS**: Linux (`x86_64`) with `git` and `bubblewrap` (`bwrap`), or macOS Apple Silicon (`arm64`, unsandboxed host mode — experimental until `v0.2.0`).
- **Agent CLI**: At least one of `codex`, `agy` (`antigravity`), `claude`, or `omp` installed and signed in.

*(No Rust toolchain is required when installing a release binary.)*

## Quick Start (3 Steps)

### 1. Install `caor`

```bash
curl -fsSL https://raw.githubusercontent.com/ZeinosNSB/caor/main/scripts/install.sh | bash
source ~/.bashrc   # or open a new terminal
```

Pin a specific release with `CAOR_VERSION=v0.1.2`. Pass `--no-path` (`bash -s -- --no-path`) to skip editing shell config files.

### 2. Check your environment

```bash
caor doctor
```

To inspect an individual CLI in detail:

```bash
caor provider-preflight codex        # or: antigravity | claude | omp
```

### 3. Start & use the daemon

```bash
caor serve ~/.local/share/caor
```

From another terminal (no JSON files needed):

```bash
caor status
caor run "Fix failing tests" "All unit tests pass"
caor objective
```

To run `caor` as a background user service on Linux instead, use [`packaging/systemd/caor.service`](packaging/systemd/caor.service):

```bash
systemctl --user enable --now caor.service
```

## Supported Agents

Default routing priority: `codex` -> `antigravity` -> `claude` -> `omp`.

| Provider | CLI | Notes |
| --- | --- | --- |
| `codex` | `codex` | OpenAI Codex CLI (MCP stdio bridge) |
| `antigravity` | `agy` | Antigravity CLI (ACP + MCP stdio bridge) |
| `claude` | `claude` | Claude Code CLI (`stream-json` + `--strict-mcp-config`) |
| `omp` | `omp` | OMP CLI (`--mode acp` + shared MCP stdio bridge) |

When `model` is omitted in runtime config, each CLI uses its own active default model.

## Optional: Herdr UI

The bundled Herdr assets are **not** installed by `scripts/install.sh`. Install them through your Herdr agent following Herdr's mod/layout guide:

- `mods/caor/` (`Orchestration` side panel)
- `mods/caor-workspace/` (`CAOR Orchestration` workspace)
- `layouts/caor.json`
- `themes/caor-day.json`, `themes/caor-night.json`

### Remote UI (macOS -> Linux)

To control a Linux `caor` daemon from Herdr on macOS over `herdr-core`:

1. Install `mods/caor` (and optionally `layouts/caor.json`) into `~/.config/herdr-app/` on macOS.
2. Connect Herdr on macOS to your Linux host.
3. Create `~/.config/herdr-app/caor-remote.json` on macOS:

```json
{
  "machine": "<linux-machine-name-in-herdr>",
  "remote_app_home": "/home/<linux-user>/.config/herdr-app"
}
```

You can optionally add `"binary": "/home/<linux-user>/.local/bin/caor"` to override the remote bridge binary path. All daemon state, sandboxing (`bwrap`), and agent CLIs continue to run natively on Linux.

## Uninstall

```bash
curl -fsSL https://raw.githubusercontent.com/ZeinosNSB/caor/main/scripts/uninstall.sh | bash
```

This removes the `caor` binary and the `# caor-path` entry added by `install.sh`. Runtime state, Herdr mods, layouts, and themes are left untouched. If `caor.service` is running, stop it with:

```bash
systemctl --user disable --now caor.service
```

<details>
<summary><strong>Advanced CLI Modes & Build from Source</strong></summary>

### CLI Usage

```text
caor doctor [STATE_DIR]
caor status [STATE_DIR]
caor objective [STATE_DIR]
caor run GOAL [CRITERION] [STATE_DIR]
caor provider-preflight (codex | antigravity | claude | omp) [STATE_DIR]
caor (serve | serve-scoped) STATE_DIR [CAOR_APP_HOME OBSERVER_JSON]
caor serve-ade-local STATE_DIR APP_TRANSPORT_DIR [--omp-upstream-url HTTPS_URL]
caor serve-omp-offline STATE_DIR OMP_EXECUTABLE BUN_EXECUTABLE [CAOR_APP_HOME OBSERVER_JSON]
caor request SOCKET < command.json
```

### Build from Source

With Rust `1.89+` (Edition 2024):

```bash
./scripts/install.sh --from-source
```

### Releases

Tagged releases (`v*`) are built automatically via [`.github/workflows/release.yml`](.github/workflows/release.yml) and publish:

- `caor-<tag>-linux-x86_64.tar.gz` (binary, `scripts/`, `packaging/`, `layouts/`, `themes/`, `mods/`, `README.md`)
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
