# Backlog

Ideas that came up while fixing false cleans for 0.7.2 and were left out on purpose. None of them is a promise.

- **Skip the compiler run for unchanged Rust files.** Needs proof that the file watcher has not missed anything, including build scripts and environment variables.
- **Other compiler configurations.** Rust targets behind `required-features`, inactive features and other platforms are not compiled. Neither does a plain `cargo check`, but the scope could say so.
- **Files outside of every `tsconfig.json`.** They are checked with default options, which `tsc -p` would not do.
- **The comparison with compilers in CI.** `scripts/truth-harness.mjs` covers 22 languages, but needs their servers and compilers, so it only runs by hand.
- **Configuration files below `build` and `dist`.** The watcher notices source files there, but not a `tsconfig.json` or `Cargo.toml`.
- **Rust edits with a restored modification time.** `cargo` itself takes such a file for unchanged, and so does every check that relies on it.
- **Closed files in TypeScript projects.** The servers notice new and deleted ones with watchers of their own, and are only told to read changed ones again. Announcing support for relative patterns would leave that to Callwake, including `node_modules`.
- **Cargo workspaces with members outside of the workspace directory.** Files there count as external, and only a limited number of external files is kept.
- **A short socket path by itself.** Where `$XDG_RUNTIME_DIR` or the home directory is too long for a Unix socket, a directory below `/tmp` would do, if both sides check that it belongs to the user.

Left out while making the shared daemon solid for 0.8.0:

- **A memory limit enforced by the operating system.** Job objects on Windows and control groups on Linux could hold servers below a limit between two measurements. macOS has nothing like it.
- **Results of the compiler before it is stopped for its memory.** A request that fails because of the memory limit could return what is known so far as `partial`.
- **Fairness between clients.** Each connection is limited to 32 requests at a time, but nothing keeps one client from occupying a language server that others need.
- **`notify` on Windows.** Since version 9, it reports lost changes there as well and could replace `DirectoryWatcher`. The tests for lost changes have to pass with it first.
- **A firm limit for remembered toolchains.** `DaemonState::toolchains` only forgets entries that are older than a minute, so many different clients within a minute make it grow for a while.
- **Errors in nested worktrees as `errors_elsewhere`.** `DiagnosticsStore::errors_outside` does not leave them out. This only matters if a crate of the main checkout includes files of such a worktree.
- **`tsserver` that hangs behind a TypeScript server.** `vtsls` passes requests on to it and may still answer others itself, so that it does not count as hung.
- **Progress for long calls.** MCP clients could be told that a server is still loading instead of waiting without a sign of life.

Left out while closing security holes for 0.8.0:

- **Packages of an untrusted Python environment.** Pyright could read them through `extraPaths` without starting the interpreter, so that fewer checks are `partial`.
- **The owner of the daemon's pipe.** Another user on Windows could create the pipe first. The client could check who owns it before it sends anything.
- **Audits on a schedule.** `cargo audit` only runs with changes, but new advisories appear at any time.
- **Logs and statistics without a home directory.** They go to `callwake` in the shared temporary directory, where another user could have created it first.
- **Paths within flags.** `RUSTFLAGS`, `CFLAGS` and the like can name files of an untrusted workspace. Removing them needs a parser for each.

Left out while running Cargo in the daemon for 0.8.0:

- **Clippy.** The daemon could run `cargo clippy` instead of `cargo check`, for users who ask for it.
- **Progress of a long compiler run.** A `partial` result could say how many crates are done.

Left out for 1.2.0:

- **Errors planted at random for more languages.** Only Python, Java, Rust and C++ were compared with the compiler in this way in projects that were not written for it ([docs/TESTING.md](TESTING.md)).
- **`kotlin-lsp` from `callwake setup`.** It is an alpha version, so setup only names its page.

Left out for 1.3.0:

- **The public log of Sigstore.** `callwake update` checks the signature and the certificate of a release, but not whether the log lists them. That needs another key and a proof of inclusion.
- **Checksums with proof in the install scripts.** They run before Callwake is there, and only compare checksums.
- **Functions in Luau that are assigned as `M.name = function(…)`.** The server does not list them, so `outline` and `find` do not either.
- **Renaming in Elixir and PowerShell.** Their servers cannot do it in a whole project, so it is refused.
- **Classes behind a move in Kotlin and C#.** `move` leaves the `package` or `namespace` line as it is, which both compilers accept.
- **More Ruby without Sorbet.** Nothing that is installed everywhere knows the types there.
