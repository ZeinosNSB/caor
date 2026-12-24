# Contributing

Thank you for your interest in contributing to **CAOR**!

## Development Setup

- **OS**: Linux (`x86_64`)
- **Toolchain**: Rust `1.89+` (Edition 2024)
- **Runtime tools**: `git` and `bubblewrap` (`bwrap`)

## Checks Before Opening a PR

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets
cargo check --workspace
```

## Guidelines

- Keep changes focused and minimal; avoid unrelated refactors or unnecessary dependencies.
- Follow existing crate boundaries (`caor-protocol` -> `caor-runtime` -> `caor-engine` -> `caor-providers` -> `caor`).
- Use [Conventional Commits](https://www.conventionalcommits.org/) for commit messages (`feat:`, `fix:`, `refactor:`, `docs:`, `chore:`).
- Update `CHANGELOG.md` when introducing user-facing changes.

## License

By contributing, you agree that your contributions will be dual-licensed under `MIT OR Apache-2.0`.
