# CAOR — Coding Agent Orchestrator Runtime

[![Release](https://img.shields.io/github/v/release/ZeinosNSB/caor)](https://github.com/ZeinosNSB/caor/releases)
[![CI](https://github.com/ZeinosNSB/caor/actions/workflows/ci.yml/badge.svg)](https://github.com/ZeinosNSB/caor/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

**CAOR** (`caor`) is a local, SQLite-backed orchestration daemon and CLI for coordinating coding agents (`codex`, `antigravity`, `claude`, `omp`) with scoped authority, durable task/attempt history, sandboxed verification, and controlled Git delivery.

## Requirements

- **OS**: Linux (`x86_64`)
- **Runtime tools**: `git` and `bubblewrap` (`bwrap`)

*(No Rust toolchain is required when installing a release binary.)*

## Install

Install the latest release binary directly from GitHub Releases:

```bash
curl -fsSL https://raw.githubusercontent.com/ZeinosNSB/caor/main/scripts/install.sh | bash
```

Pin a specific version:

```bash
curl -fsSL https://raw.githubusercontent.com/ZeinosNSB/caor/main/scripts/install.sh | CAOR_VERSION=v0.1.2 bash
```

The installer downloads `caor-<tag>-linux-x86_64.tar.gz` from GitHub Releases, verifies its checksum against `SHA256SUMS.txt`, installs `caor` to `~/.local/bin/caor` (no `sudo` required), and adds `~/.local/bin` to your shell `PATH` (`~/.bashrc`, `~/.zshrc`, `~/.config/fish/config.fish`, or `~/.profile`). Pass `--no-path` (via `bash -s -- --no-path`) to skip editing shell config files.

Reload your shell afterwards (or run `source ~/.bashrc` / equivalent).

## Quick Start

```bash
# Check provider availability
caor provider-preflight codex
caor provider-preflight antigravity
caor provider-preflight claude
caor provider-preflight omp

# Start the orchestration daemon
caor serve ~/.local/share/caor

# Start in scoped mode
caor serve-scoped ~/.local/share/caor

# Send a JSON command over the Unix socket
caor request ~/.local/share/caor/operator.sock < command.json
```

### Usage

```text
caor (serve | serve-scoped) STATE_DIR [CAOR_APP_HOME OBSERVER_JSON]
caor serve-ade-local STATE_DIR APP_TRANSPORT_DIR [--omp-upstream-url HTTPS_URL]
caor serve-omp-offline STATE_DIR OMP_EXECUTABLE BUN_EXECUTABLE [CAOR_APP_HOME OBSERVER_JSON]
caor provider-preflight (codex | antigravity | claude | omp) [STATE_DIR]
caor request SOCKET < command.json
```

For running `caor` as a background user service, see [`packaging/systemd/caor.service`](packaging/systemd/caor.service).

## Supported Providers

Default routing priority: `codex` -> `antigravity` -> `claude` -> `omp`.

- **`codex`**: OpenAI Codex CLI (MCP stdio bridge)
- **`antigravity`**: Antigravity CLI (`agy`, ACP + MCP stdio bridge)
- **`claude`**: Claude Code CLI (`-p --input-format text --output-format stream-json --strict-mcp-config`)
- **`omp`**: OMP CLI (`--mode acp` + shared MCP stdio bridge)

When `model` is omitted in runtime config, each CLI uses its own active default model.

## Uninstall

```bash
curl -fsSL https://raw.githubusercontent.com/ZeinosNSB/caor/main/scripts/uninstall.sh | bash
```

This removes the `caor` binary and the `# caor-path` entry added by `install.sh`. Runtime state, Herdr mods, layouts, and themes are left untouched. If `caor.service` is active, stop it with:

```bash
systemctl --user disable --now caor.service
```

## Herdr Mods, Layout & Themes

The optional Herdr integration assets bundled in this repository are **not** installed by `scripts/install.sh`. Install them separately through your Herdr agent following Herdr's mod/layout installation guide:

- `mods/caor/` (`Orchestration` side panel mod)
- `mods/caor-workspace/` (`CAOR Orchestration` workspace mod)
- `layouts/caor.json`
- `themes/caor-day.json`, `themes/caor-night.json`

### Remote UI (macOS -> Linux)

To control a Linux `caor` daemon from the Herdr app on macOS over `herdr-core`:

1. Install `mods/caor` (and optionally `layouts/caor.json`) into `~/.config/herdr-app/` on macOS.
2. Connect Herdr on macOS to your Linux host.
3. Create `~/.config/herdr-app/caor-remote.json` on macOS:

```json
{
  "machine": "<linux-machine-name-in-herdr>",
  "remote_app_home": "/home/<linux-user>/.config/herdr-app",
  "binary": "/home/<linux-user>/.local/bin/caor"
}
```

`binary` is optional; when omitted, the mod reads `operator-bridge-binary` from the Linux host. All daemon state, sandboxing (`bwrap`), and agent CLIs continue to run natively on Linux.

## Releases

Tagged releases (`v*`) are built automatically via GitHub Actions ([`.github/workflows/release.yml`](.github/workflows/release.yml)) and published with:

- `caor-<tag>-linux-x86_64.tar.gz` (binary, `scripts/`, `packaging/`, `layouts/`, `themes/`, `mods/`, `README.md`)
- `SHA256SUMS.txt`

See [CHANGELOG.md](CHANGELOG.md) for release notes.

## Build from Source (Optional)

With Rust `1.89+` (Edition 2024):

```bash
./scripts/install.sh --from-source
```

## Contributing & Security

- Contributions: see [CONTRIBUTING.md](CONTRIBUTING.md).
- Security vulnerabilities: see [SECURITY.md](SECURITY.md).

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.
