# Security Policy

## Supported Versions

| Version | Supported |
| --- | --- |
| `main` | Yes. Fixes are made here first |
| [Latest release](https://github.com/fxmacaco/callwake/releases/latest) | Yes |
| Anything older | No |

`callwake --version` prints your version, and `callwake update` installs the latest one. If you built Callwake yourself, update the checkout and install it again.

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Report vulnerabilities privately with GitHub's [private vulnerability reporting](https://github.com/fxmacaco/callwake/security/advisories/new) (**Security** → **Advisories** → **Report a vulnerability**). Only the maintainers can read the report. Include:

- Affected version, OS, and component (daemon, MCP server, CLI, or local dashboard)
- Minimal reproduction steps or proof-of-concept
- Expected vs. actual behavior and security impact

We aim to acknowledge reports within 48 hours and coordinate a fix before public disclosure.

## Threat Model & Security Boundaries

[docs/SECURITY.md](docs/SECURITY.md) has the details, a test for every claim, and what is [not covered](docs/SECURITY.md#not-covered). In brief:

- **No programs from an untrusted repository:** Language servers and other tools inside a workspace only run after you have listed it in your own configuration, and nothing above the git root counts as part of it. A `callwake.toml` cannot name a command. See [Programs of the workspace](docs/SECURITY.md#programs-of-the-workspace).
- **No secrets for the daemon or language servers:** They get a short list of known variables, without tokens, keys, passwords or SSH variables. See [Environment](docs/SECURITY.md#environment).
- **Files stay inside the workspace:** Paths that leave it are rejected, including links, junctions and network paths, and files above 16 MiB are not read. See [Files](docs/SECURITY.md#files).
- **One channel per user:** A Unix socket or named pipe that only your user can open. See [Local IPC](docs/SECURITY.md#local-ipc).
- **Zero telemetry:** Only `update`, `doctor` and `ui` connect to GitHub, and `CALLWAKE_NO_UPDATE_CHECK=1` turns off the daily check of the last two. `setup` downloads language servers from their makers, after it has asked. The dashboard only listens on `127.0.0.1`. See [Network](docs/SECURITY.md#network).
- **Verifiable releases:** Archives carry a signed attestation of the workflow and tag that built them, and `callwake update` only installs them with a valid one. See [Releases](docs/SECURITY.md#releases).
- **Code only changes when asked:** `rename`, `move`, `delete`, `check --fix` and `undo` are the only commands that change source code. If a change leads to new errors, all files get their old content back. See [Files](docs/SECURITY.md#files).

Language servers are not sandboxed. `rust-analyzer`, for example, runs build scripts and procedural macros, so open an untrusted Rust project with the same care as in an editor.
