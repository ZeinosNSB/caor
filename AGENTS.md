# Repository Guidelines

## Project Structure

CAOR is a Linux daemon and CLI for coordinating coding agents. The root package contains the CLI in `src/main.rs`, daemon wiring in `src/service/`, and IPC handlers in `src/ipc/`.

- `crates/caor-engine/` handles scheduling, SQLite storage, and Git delivery. Its schema lives in `src/migrations/schema.sql` within the crate.
- `crates/caor-protocol/` defines shared contracts, and `crates/caor-providers/` contains provider adapters.
- `crates/caor-runtime/` manages process execution and embeds the standalone `caor-verify-runner`.
- `roles/` holds agent role definitions. Optional Herdr integrations and assets live in `mods/`, `layouts/`, and `themes/`. Install scripts and the systemd unit live in `scripts/` and `packaging/systemd/`.

## Build and Development

Use Rust 1.89 or newer (edition 2024). Install Git and Bubblewrap (`bwrap`) for local runtime use.

- `cargo build --locked` builds the root `caor` binary.
- `cargo run -- serve ~/.local/share/caor-dev` starts the daemon with a dedicated development state directory.
- `cargo fmt --all -- --check` checks formatting. Use `cargo fmt --all` to apply it.
- `cargo clippy --workspace --all-targets` lints all workspace targets.

## Coding Style

Follow rustfmt defaults, including four-space indentation. Use `snake_case` for modules and functions, and `UpperCamelCase` for types. Workspace lints deny `dbg!` and `todo!`.

## Testing

Use Rust's built-in test harness and keep unit tests alongside the implementation in `#[cfg(test)]` modules. Name tests after the behavior they check, such as `same_tree_rejects_modified_content`. Run `cargo test --workspace` to include member crates, or `cargo test -p caor-engine <test_filter>` for a focused run.

## Commits and Pull Requests

Follow the scoped Conventional Commit subjects in Git history, such as `feat(providers): …` and `fix(claude): …`. In the pull request, summarize the behavior change, list the checks you ran, and link any related issue. Include screenshots for visible Herdr changes when they clarify the result.

## Code Navigation

If the repository root contains `.codegraph/`, use `codegraph_explore` or `codegraph explore "<symbol or question>"` before searching or reading source files. Skip CodeGraph when the index is absent.
