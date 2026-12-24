# Security Policy

## Reporting a Vulnerability

CAOR executes local agent CLIs, Unix socket IPC, Git operations, and sandboxed verification commands. Please **do not** report security vulnerabilities through public GitHub issues.

Instead, use GitHub's private vulnerability reporting on this repository (**Security -> Advisories -> Report a vulnerability**) and include:

- A clear description of the issue and its potential impact.
- Steps to reproduce or a minimal proof of concept.
- Affected version/commit and OS/toolchain details.

## Supported Versions

Only the latest tagged release on `main` receives security fixes.

## Scope Notes

- Local `bwrap` sandbox boundaries, Unix socket peer UID checks, scoped MCP bridges, and Git worktree delivery paths are in scope.
- Issues that require already-compromised host root access or third-party provider CLI vulnerabilities should be reported to the respective upstream project.
