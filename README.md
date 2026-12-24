# CAOR — Coding Agent Orchestrator Runtime

**CAOR** (`caor`) is a local, SQLite-backed orchestration daemon and CLI for coordinating coding agents (`omp`, `codex`, `antigravity`) with scoped authority, durable task/attempt history, sandboxed verification, and controlled Git delivery.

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
curl -fsSL https://raw.githubusercontent.com/ZeinosNSB/caor/main/scripts/install.sh | CAOR_VERSION=v0.1.0 bash
```

The installer downloads `caor-<tag>-linux-x86_64.tar.gz` from GitHub Releases, verifies its checksum against `SHA256SUMS.txt`, installs `caor` to `~/.local/bin/caor` (no `sudo` required), and adds `~/.local/bin` to your shell `PATH` (`~/.bashrc`, `~/.zshrc`, `~/.config/fish/config.fish`, or `~/.profile`). Pass `--no-path` (via `bash -s -- --no-path`) to skip editing shell config files.

Reload your shell afterwards (or run `source ~/.bashrc` / equivalent).

## Quick Start

```bash
# Check provider availability
caor provider-preflight codex
caor provider-preflight antigravity

# Start the orchestration daemon
caor serve ~/.local/share/caor

# Start in scoped mode
caor serve-scoped ~/.local/share/caor

# Send a JSON command over the Unix socket
caor request ~/.local/share/caor/operator.sock < command.json
```

### Usage

```text
caor (serve | serve-scoped) STATE_DIR [P1_APP_HOME OBSERVER_JSON]
caor serve-ade-local STATE_DIR APP_TRANSPORT_DIR [--omp-upstream-url HTTPS_URL]
caor serve-omp-offline STATE_DIR OMP_EXECUTABLE BUN_EXECUTABLE [P1_APP_HOME OBSERVER_JSON]
caor provider-preflight (codex | antigravity) [STATE_DIR]
caor request SOCKET < command.json
```

For running `caor` as a background user service, see [`packaging/systemd/caor.service`](packaging/systemd/caor.service).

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

## Releases

Tagged releases (`v*`) are built automatically via GitHub Actions ([`.github/workflows/release.yml`](.github/workflows/release.yml)) and published with:

- `caor-<tag>-linux-x86_64.tar.gz` (binary, `scripts/`, `packaging/`, `layouts/`, `themes/`, `mods/`, `README.md`)
- `SHA256SUMS.txt`

## Build from Source (Optional)

With Rust `1.89+` (Edition 2024):

```bash
./scripts/install.sh --from-source
```
