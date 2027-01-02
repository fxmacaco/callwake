# AGENTS.md

Instructions for coding agents and contributors working **on** this repository. To learn how to **use** Callwake in another project, read [skills/callwake/SKILL.md](skills/callwake/SKILL.md).

Callwake is one Rust binary that keeps language servers running between calls. It contains a CLI, a background daemon, an MCP stdio server with nine tools (`check`, `impact`, `context`, `outline`, `rename`, `delete`, `tests`, `review`, `unused`) for its fourteen commands and a local dashboard. [ARCHITECTURE.md](ARCHITECTURE.md) explains how they work together.

## Repo map

| Path | Contents |
| --- | --- |
| `src/main.rs`, `src/cli.rs` | Entry point, command line, `doctor`, exit codes |
| `src/tools/` | The fourteen commands that are tools, and `hook`: path confinement, requests, text and JSON output. `dependents.rs` finds files by their imports, `edits.rs` changes code and takes it back, `undo.rs` does so later, `imports.rs` corrects imports, `leftovers.rs` finds unused files and libraries, `map.rs` describes a project, `several.rs` answers for several names, `changes.rs` asks git what has changed, `guard.rs` decides whether an agent may finish, and `before.rs` answers before it reads or edits, `links.rs` and `path_moves.rs` know how the newer languages refer to other files, and `script_tests.rs` how they run tests |
| `src/mcp/stdio.rs` | MCP JSON-RPC loop and tool schema |
| `src/daemon/client.rs` | Connects to the daemon and starts it on demand |
| `src/daemon/server/` | The daemon: lifecycle, connections, RPC handlers, session pool, checks of Rust (`compile.rs`) |
| `src/daemon/cargo.rs` | Runs `cargo check` and tells what its result covers |
| `src/daemon/registry.rs` | Built-in language servers, their discovery, `config.toml` and `callwake.toml` |
| `src/daemon/trust.rs` | Which programs of a workspace may run |
| `src/environment.rs` | Environment variables for the daemon and language servers |
| `src/daemon/languages.rs` | The languages, their files and manifests, and those that a user has added |
| `src/daemon/root.rs` | Project roots, path confinement |
| `src/daemon/zig.rs`, `src/daemon/scripts/` | Checks of Zig, PowerShell and Bash with their own programs |
| `src/daemon/files.rs` | Reading files of a workspace, with a size limit |
| `src/daemon/sync.rs`, `src/daemon/listing.rs` | Open documents, file watching, and the files in watched directories |
| `src/ipc/` | Framing and handshake, Unix sockets (`unix.rs`), Windows named pipes and file watching (`windows.rs`), process trees (`processes.rs`) |
| `src/lsp/` | LSP client, diagnostics store, readiness, status of results (`verdict.rs`), symbol lookup (`fuzzy.rs`, `symbols.rs`), how servers start and differ (`launch.rs`, `profile.rs`), switches in files that turn checks off (`switches.rs`), and a module for what is special about the server of each language, such as `java.rs`, `clangd.rs` or `scala.rs` |
| `src/stats/`, `src/ui/`, `src/bench/` | Local statistics, dashboard, `callwake bench` |
| `src/setup.rs`, `src/install/`, `src/update.rs` | `callwake setup` with the archives of language servers, MCP client setup, self-update |
| `src/provenance.rs` | Checks that a release was built by the workflow of this repository |
| `src/error.rs` | `CallwakeError` and `DaemonError` |
| `tests/` | End-to-end suites; `tests/support/` contains a scripted language server. `security.rs` and `repository_policy.rs` prove `docs/SECURITY.md` |
| `bench/video/` | Measures and draws the animated comparison in the README |
| `docs/` | User documentation: configuration, security model, benchmarks, and how answers are compared with those of compilers (`TESTING.md`) |
| `scripts/` | `truth-harness.mjs` with `truth-languages.mjs`, `bench-v070.mjs` and `verify-gopls.mjs`, for Node.js without packages |
| `build.rs` | Embeds `assets/callwake.ico` into Windows binaries |

## Commands

```bash
cargo build                                  # debug binary
cargo build --release                        # optimized for size, takes minutes
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo test --lib fuzzy                       # one module
cargo test --test phase2_sessions_and_ipc    # one suite
node scripts/truth-harness.mjs               # compares check and hook with cargo, tsc and pyright
node scripts/truth-harness.mjs --only go,java,cpp     # with go, Gradle, and clang++ or g++
node scripts/truth-harness.mjs --only csharp,kotlin   # with dotnet and Gradle, if their servers are on the PATH
node scripts/truth-harness.mjs --only dart,php,lua    # and 11 more, see docs/TESTING.md
node scripts/verify-gopls.mjs                # check, impact and outline with the real gopls
cargo deny check                             # needs: cargo install cargo-deny --locked
cargo audit --deny warnings                  # needs: cargo install cargo-audit --locked
cargo package --list --allow-dirty           # files that go into the crate
bash .github/scripts/check-hygiene.sh        # looks at tracked files and commit messages
```

The minimum supported Rust version is `rust-version` in `Cargo.toml`. CI builds with it.

`unix.rs`, `windows.rs` and other `cfg` code is only compiled for its platform. After changing it, lint the other platforms as well. This needs no linker for them:

```bash
rustup target add x86_64-unknown-linux-gnu aarch64-apple-darwin
cargo clippy --all-targets --target x86_64-unknown-linux-gnu -- -D warnings
```

## Run it locally

```bash
cargo run -- doctor                          # language servers found, daemon state
cargo run -- check src/lib.rs                # starts the daemon on the first call
cargo run -- status
cargo run -- stop
```

- The daemon keeps running after a command and uses the code it was started with. A new build of the same version does **not** replace it, so run `cargo run -- stop` before testing a change. On Windows, a running daemon also locks its binary and makes the next build fail.
- An installed Callwake and your build share one daemon per user.
- Set `CALLWAKE_STATS_PATH` to a temporary file to keep test calls out of your own statistics.
- The daemon and the MCP server log to files. `doctor` prints the directory.

## Invariants

Do not break these without discussing it in an issue first.

1. **One binary, one crate.** Everything ships in `callwake`, without a runtime or helper executables.
2. **No configuration needed.** Servers are discovered in the project, on `PATH` and where `setup` puts them. Configuration may refine this but is never required.
3. **One persistent daemon per user.** Tools reach language servers through it. Only when a sandbox denies IPC does a request run inside the calling process.
4. **`stdout` belongs to the payload.** The daemon and the MCP server never print. They use `FileLogger`.
5. **The MCP schema stays small.** Every client pays for it. `MAX_MCP_SCHEMA_CHARS` (2,120) and `MAX_MCP_SCHEMA_TOKENS` (530) in `src/mcp/stdio.rs` are enforced by tests. Do not raise them for a new feature: let it share a tool, or shorten something else. The same goes for `skills/callwake/SKILL.md`, which an agent reads as a whole.
6. **Repositories are untrusted.** Programs in a workspace never run unless the user trusts it, a `callwake.toml` cannot name a command that the user has not allowlisted, and requested paths cannot leave the workspace. Start child processes with the environment from `src/environment.rs` and read files of a workspace with `src/daemon/files.rs`, and look for them with `metadata_on_disk` from `src/daemon/root.rs`. Every claim in [docs/SECURITY.md](docs/SECURITY.md) names a test that proves it.
7. **Incomplete results say so.** Every result of `check` and `hook` states `complete`, `partial`, `stale` or `unavailable` and its scope. Only `complete` may be called clean. The CLI exits with 0, 3, 3 and 1. The other tools end with a warning while a server is loading and exit with 3. JSON has `"indexing": true` for everything incomplete.
8. **No telemetry, and no network access from the tools.** Only `update`, `doctor` and `ui` contact GitHub, and only `setup` downloads language servers, after it has asked.
9. **Mixed versions keep working.** Bump `PROTOCOL_VERSION` in `src/lib.rs` for incompatible IPC changes. New optional fields need `#[serde(default)]`.

## Conventions

- No `unwrap()` or `expect()` in library code outside tests. Return `CallwakeError`. Clippy enforces this.
- `unsafe` is denied by default. It is only for system calls, with an `#[allow(unsafe_code, reason = "...")]` on the item that needs it and a `SAFETY` comment on every block. Only `src/ipc/windows.rs`, which consists of Win32 wrappers, is allowed as a whole.
- Start language servers and helper processes directly, never through `sh -c` or `cmd /c`. The only exception is opening the default browser on Windows (`cmd /C start` in `src/ui/mod.rs`).
- Do blocking file system or process work in `spawn_blocking`, and never hold the session pool lock across an `await`.
- Comments explain why, not what. Match the surrounding style.
- Prefer the standard library and existing dependencies. A new dependency must pass `cargo deny check`.
- Keep unit tests next to the code in `#[cfg(test)]`. The `phase*` suites have their own `main`: a new test only runs once it is listed in `TESTS` at the top of the file.

## Pull request checklist

- [ ] One concern, with a [Conventional Commits](https://www.conventionalcommits.org/) message in English
- [ ] `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test --all-targets` pass
- [ ] Tests cover the new behavior or the fixed bug
- [ ] `scripts/truth-harness.mjs` finds no false clean in the languages concerned if diagnostics or synchronization changed, and has a case for a corrected mistake ([docs/TESTING.md](docs/TESTING.md))
- [ ] Platform-specific code is linted for the other platforms
- [ ] `CHANGELOG.md` has an entry under `[Unreleased]` if users notice the change
- [ ] `README.md`, `ARCHITECTURE.md`, `docs/`, `llms.txt` with its copy in `site/`, `site/index.html` and `skills/callwake/SKILL.md` match changed flags or output
- [ ] New versions of language servers in `src/setup.rs` come with the checksums that their makers publish
- [ ] Numbers in documentation come from a command you ran
