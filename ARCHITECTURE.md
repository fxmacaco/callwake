# Architecture

Callwake exists because language servers are accurate but slow to start. It keeps them running in a background daemon and gives short-lived callers, such as shells and coding agents, a small interface to them. It has no parser, type checker or index of its own: every diagnostic, reference and signature comes from a language server, or for `check` from a program that knows more than the server: Cargo for Rust, the compiler for Zig, PSScriptAnalyzer and ShellCheck.

This document describes the code as it is. For user-facing behavior see [docs/CONFIGURATION.md](docs/CONFIGURATION.md), for the threat model [docs/SECURITY.md](docs/SECURITY.md), and for how the answers are compared with those of real compilers [docs/TESTING.md](docs/TESTING.md).

## Overview

```text
 shell            MCP client                         browser
   │                  │ JSON-RPC lines over stdio       │ HTTP, 127.0.0.1 only
   ▼                  ▼                                 ▼
┌───────────┐   ┌──────────────┐                 ┌─────────────┐
│ CLI       │   │ callwake mcp │                 │ callwake ui │
│ cli.rs    │   │ mcp/stdio.rs │                 │ ui/mod.rs   │
└─────┬─────┘   └──────┬───────┘                 └──┬───────┬──┘
      └───── tools/ ───┘                            │       │ reads
               │ daemon/client.rs                   │       ▼
               │                             status │    stats ledger (JSON file),
               ▼                                    ▼    written by the CLI and MCP
   ┌──── ipc/: Unix socket or Windows named pipe ─────┐
   │  4-byte length + JSON, starts with a handshake   │
   └────────────────────────┬─────────────────────────┘
                            ▼
   ┌──────────── daemon, one per user ────────────────┐
   │ server/connection.rs → server/handlers.rs        │
   │ server/documents.rs    confine and sync the file │
   │ server/pool.rs         up to 6 warm sessions     │
   │ server/compile.rs      runs cargo check          │
   └──────┬───────────────────┬───────────────────┬───┘
          │ LSP over stdio    │                   │      lsp/client.rs
          ▼                   ▼                   ▼
    rust-analyzer           vtsls              pyright
```

All boxes labeled `callwake`, the CLI and the daemon are the same executable with different arguments.

## Path of a request

`callwake impact src/a.ts foo` runs through these steps:

1. `src/tools/impact.rs` resolves the path and rejects it if it leaves the workspace.
2. `src/daemon/client.rs` connects to the daemon, starts it if necessary and sends `lsp/impact` with the client's `PATH` and toolchain variables.
3. `src/daemon/server/documents.rs` confines the path again, to the workspace that every request has to name, finds the project and gets a session from the pool. It then forwards file changes and brings the document up to date with the disk.
4. `src/daemon/server/handlers.rs` locates the symbol and requests its references, repeating this if the project was still loading.
5. `src/tools/impact.rs` ranks, filters and shortens the result, and formats it as text.
6. `src/cli.rs` prints the text, or the result as JSON with `--json`. For MCP calls, `src/mcp/stdio.rs` wraps the text in a JSON-RPC response.
7. The calling process records the call in the local statistics.

The daemon returns data. Everything about presentation, such as ranking, limits and text, is up to the calling process.

## Daemon lifecycle

**Start.** There is no service to install. If a tool cannot connect, `start_daemon` in `src/daemon/client.rs` takes a per-user startup lock (`flock` on Unix, a named mutex on Windows), checks again, and starts `callwake daemon --foreground` detached. It then waits up to 15 seconds for the daemon to answer, and starts it again every two seconds, because a daemon that is still shutting down keeps the channel to itself. A daemon that accepts a connection but does not complete the handshake within ten seconds is reported as an error and not replaced.

**Versions.** Every connection starts with a handshake (`evaluate_handshake` in `src/ipc/mod.rs`):

| Client | Daemon's reaction |
| --- | --- |
| Newer than the daemon | Shuts down, and the client starts its own version |
| Same version, or older with the same `PROTOCOL_VERSION` | Serves it |
| Older with another protocol | Rejects it and keeps running |

An old binary somewhere on `PATH` can therefore never replace a newer daemon.

**Watchdog.** Every five seconds, `src/daemon/server/lifecycle.rs`

- shuts down sessions that were idle for 15 minutes (`CALLWAKE_IDLE_TIMEOUT_SECS`),
- removes sessions whose server has exited,
- stops servers that use more than 2 GiB of memory, or 4 GiB for Kotlin, together with their child processes, once no request uses them,
- stops servers while all of them together use more than three quarters of the physical memory (`CALLWAKE_MAX_MEMORY_MB`): first unused ones, starting with the least recently used, and then those with requests, starting with the largest,
- stops the least recently used sessions above the limit that were in use before, and
- stops the daemon itself once it is idle for the same time and has no sessions left.

**Process trees.** The process Callwake starts is often only a launcher: `pyright-langserver.exe` from pip starts Python, which starts Node.js. `src/ipc/processes.rs` therefore treats each server as a tree that is measured and ended as a whole, and independently of the other servers. On Windows, the tree is a job object of its own, which the process joins before it runs its first instruction. On Unix, it is a process group. A task in `src/lsp/client.rs` owns the process and ends the rest of the tree when it exits. Unix processes get `SIGTERM` first, and `SIGKILL` if any of the group is left after 300 ms.

**End.** On `callwake stop`, Ctrl-C, or `SIGTERM` and `SIGHUP` on Unix, the daemon shuts down its servers and gives open connections one second to deliver their last responses. Requests in progress fail before their server is told to stop, because servers reject what they have not finished, which looks like an answer. They get an error code of their own (`DAEMON_STOPPING_CODE`), and clients send them again to the next daemon. If it is killed instead, the job objects end the servers on Windows and `PR_SET_PDEATHSIG` on Linux. macOS has no equivalent, so servers there depend on noticing that their input was closed.

**Fallback.** If a sandbox denies access to the channel, the request runs on a daemon state inside the calling process. One CLI command then pays for a cold start every time, while `callwake mcp` keeps that state for as long as it runs.

## IPC

| | Linux, macOS | Windows |
| --- | --- | --- |
| Module | `src/ipc/unix.rs` | `src/ipc/windows.rs` |
| Channel | Unix domain socket `callwake.sock` in `$XDG_RUNTIME_DIR/callwake` or `~/.cache/callwake` | Named pipe `\\.\pipe\callwake-<user-hash>` |
| Access | Socket `0600`, directory `0700` | Access list with only the user's SID, remote clients rejected |

A frame is a 4-byte big-endian length followed by JSON, at most 64 MiB. The methods are `lsp/check`, `lsp/impact`, `lsp/rename`, `lsp/move`, `lsp/context`, `lsp/outline`, `lsp/imports`, `lsp/warm`, `daemon/status`, `daemon/shutdown`, `daemon/ping` and `daemon/cancel`.

A client uses one connection for all of its requests, including concurrent ones. The CLI opens it for a command, and the MCP server keeps it until the daemon is replaced. The daemon works on up to 32 requests of a connection at a time and holds up to 1,024. Responses are sent as they finish and matched by `id`.

**Cancellation.** If a caller gives up, the client sends `daemon/cancel` with the `id` of the request. The daemon only looks for it among the requests of the same connection. When a connection ends, all of its requests are cancelled. Either way, the language server receives `$/cancelRequest` for what it is still working on. Two things go on: a start of a language server, which the next request takes over, and bringing documents up to date, because a message that was only half accounted for would leave the server with another text than Callwake thinks.

**Deadlines.** The daemon answers every request within 120 seconds (`CALLWAKE_REQUEST_TIMEOUT_SECS`), if need be with an error. The client asks every 30 seconds with `daemon/ping` whether the daemon is still working, and gives up if there is no answer within ten. This does not count as one of the 32 requests, or else a busy daemon would look like a dead one.

## Sessions and server discovery

A session is one running language server. Its key (`SessionKey` in `src/daemon/server/session.rs`) consists of the directory of the project, the git worktree, the language, with TypeScript and JavaScript sharing one, and the toolchain of the client. The packages of a monorepo and the worktrees of a repository get separate servers.

The directory is normally that of the nearest manifest (`src/daemon/root.rs`). A module of a Gradle or Maven build, or a C# project, cannot be understood without the others, though. For these, it is the directory of the whole build, or the innermost one with all projects that a `<ProjectReference>` leads to. What is watched may be more than that: the whole checkout if the manifest names a directory outside of its own, and for C and C++ in any case, because an `#include` can lead anywhere.

The toolchain is a hash (`toolchain_id` in `src/daemon/registry.rs`) of the language servers and programs such as `python`, `node` and `cargo` that the `PATH` of the client leads to, and of the variables that decide what a server reports, such as `VIRTUAL_ENV` and `RUSTFLAGS`. Clients before 0.8.0 do not send their variables and get those of the daemon, so they never share a server with newer ones. Two clients that only differ in other ways share a server. It is computed again after a minute.

A linked worktree may be inside of the main checkout. Its files belong to its own sessions only: the watcher, checks of a directory and the stored diagnostics of the main checkout leave them out.

`src/daemon/server/pool.rs` keeps at most six sessions (`CALLWAKE_MAX_SERVERS`) and evicts the least recently used one. Every request holds a lease on its session, and a session with leases is never evicted, so there can be more than six for a while. Concurrent requests for the same new workspace share one start, and a slow start does not hold up other workspaces. A session is replaced when its server exits, the git branch or a `tsconfig.json` changes, packages are installed or removed, or it is not known which files changed. A request that fails because the server died is repeated once on a new session, unless it was stopped for its use of memory.

**Hung servers.** After a request that timed out or was abandoned, and after a check that is not complete, `src/lsp/client.rs` sends the server a request that it has to reject. If the server says nothing at all until five seconds after it was asked, it is ended, and requests that came later are repeated on a new one. Two things give it more time, namely half of the time that a request may take, which is 60 seconds by default:

- An older request still waits for it. A client that gives up early must not end what others wait for.
- It replaces a server that was hung, and has not answered anything yet. Pyright says nothing while it analyzes a large file, and would otherwise be replaced over and over.

A server that leaves a message unread for the longer time is ended even if it is not silent. Messages to a server are written by a task of their own, so an abandoned request never leaves half a message behind.

**Installed packages.** Servers notice new packages late or never, and the watcher leaves out their directories because of their size. `src/daemon/dependencies.rs` compares the times of the files that package managers write to `node_modules`, and of the package directories of Python environments, with those at the start of the server. A server that is not in use is stopped within seconds after such a change, or after its project was deleted. On Windows, Node.js reports the removal of a watched directory without end, so a TypeScript server would keep a processor busy from `npm ci` until the next request.

**Watched files.** `src/daemon/sync.rs` collects the changes of a workspace until the next request passes them on. When a directory is moved away, no platform says what was in it, so `src/daemon/listing.rs` keeps the names of all files, and each one is reported as deleted. If a path is gone that was never listed, or changes were lost, the session is replaced. On Linux, a new directory is only watched once it has been reported. It is listed after that, and if it is gone by then, nobody knows what was in it and the session is replaced as well. macOS reports changes up to a tenth of a second late or more. So on macOS and Linux, each request creates a file in a directory of Callwake that is watched as well, and waits for its report: changes are reported in order, so the earlier ones are known by then. Shortly after it starts to watch, macOS may report that file some milliseconds before others that were changed earlier, so there each request waits for a second file, created after the report of the first.

`resolve_server` in `src/daemon/registry.rs` chooses the server. Configuration is optional and comes first:

1. A `callwake.toml` next to the project manifest names a built-in server or an allowlisted binary. If that server is not installed, the request fails.
2. `[presets]` in the user's global `config.toml` names a preferred built-in server. If it is not installed, the search continues.
3. Otherwise, the first built-in server found is used, in the order of the table below. Any server installed in a trusted project wins over all others.

Built-in servers are looked for in these places:

1. The project's own tools: `.venv`, `venv` and `.conda` for Python, `node_modules/.bin` for TypeScript, JavaScript and Python, up to the root of the git repository. Only directories that the user lists in `trusted_workspaces` count (`src/daemon/trust.rs`).
2. The `PATH` of the client that sent the request.
3. The `PATH` the daemon was started with.
4. The directory that `callwake setup` installs to (`src/setup.rs`).

| Language | Built-in servers, in order of preference |
| --- | --- |
| TypeScript, JavaScript | `vtsls`, `tsc`, `typescript-language-server` |
| Python | `basedpyright`, `pyright` |
| Rust | `rust-analyzer` |
| Go | `gopls` |
| Java | `jdtls` |
| Kotlin | `kotlin-lsp`, also under the name `intellij-server` |
| C# | `roslyn-language-server`, `csharp-ls` |
| C, C++ | `clangd` |
| Dart | `dart language-server` |
| PHP | `phpantom_lsp` |
| Vue | `vtsls` or `typescript-language-server`, with the plugin of Vue |
| Svelte | `svelteserver`, and for the scripts of the project those of TypeScript with a plugin |
| Lua, Luau | `lua-language-server`, `luau-lsp` |
| Elixir | `expert` |
| Swift | `sourcekit-lsp` |
| Zig | `zls`, with `zig` for `check` |
| Scala | `metals` |
| Ruby | `sorbet` if the project has `sorbet/config`, otherwise `ruby-lsp` |
| PowerShell, Bash | PowerShell Editor Services, `bash-language-server`, with PSScriptAnalyzer and `shellcheck` for `check` |

Those for Java, Kotlin, C#, Elixir, Swift, Scala, Zig and Ruby run the build or other code of a project to load it, so they only start in `trusted_workspaces`.

`tsc` is a server itself since TypeScript 7, and an older one is passed over. It comes first if the project uses version 7 or later, and last if it uses an older one, so that the results are those of its own compiler. If they are not, because no such server is installed or the project is not trusted, `check` is `partial`.

Servers in `PATH` can run programs of the project as well: TypeScript servers load its compiler and BasedPyright starts the interpreter of its virtual environment. In an untrusted project, `src/lsp/untrusted.rs` turns this off with `initializationOptions` and finds out whether that changes the result, which is then `partial`.

The daemon and the servers do not inherit the environment. `src/environment.rs` picks the variables that are passed on.

## Languages

`Language` in `src/daemon/languages.rs` knows the files, manifests and comments of each language. Everything that only concerns one server is in a module of its own in `src/lsp/`, such as `src/lsp/dart.rs` or `src/lsp/scala.rs`, and the differences that many have are in two places:

- `src/lsp/launch.rs` puts together how a server starts: arguments, options, settings, variables, and the *gap*, which is what the server cannot do in this project. With a gap, a check is `partial`.
- `src/lsp/profile.rs` says how a server spells addresses of files, whether it repeats its reports, whether it has reported by the time it answers, and what it never looks for. The last one becomes the note of a clean result.

A language of the user's own configuration is `Language::Custom`, with what the configuration says about it. Nothing is known about its server. If that one only reports on its own, and the user does not say that its reports come before its answers, a check is never `complete`.

Names of symbols differ as well: one server says `tax(net)`, another `Shop.Cart#tax/1`. `src/lsp/symbols.rs` brings them into one form, so that every tool can look for `Cart.tax`.

## Knowing when an answer is complete

Most servers answer while they are still loading, from whatever they know by then, and the answer looks complete. Every result of `check` therefore has a status, defined in `src/lsp/verdict.rs`: `complete`, `partial`, `stale` or `unavailable`. An unknown status counts as `partial`, and only `complete` may be shown as clean. Three modules decide which one it is.

**`src/lsp/readiness.rs`** tracks whether the project has been loaded. Each server announces it differently: `rust-analyzer` with its `quiescent` status, Pyright and BasedPyright with a log message about the source files found, `vtsls` and `typescript-language-server` with the end of a progress report. `jdtls` sends a status once it has imported the build, `metals` once it has indexed it, and the C# server of Microsoft a notification once it has loaded all projects. `kotlin-lsp` reports when it has imported the build, but finds no errors in anything for some seconds after that, so `src/lsp/kotlin.rs` runs its command `wait-for-highwatermark` before each question. TypeScript 7 loads what it needs before it answers, so that nothing has to be waited for, and `clangd` takes each file on its own. Requests wait for that signal, by default between 15 seconds for TypeScript and Python and 45 for languages with a build that takes long, such as Java, Scala and Swift (`CALLWAKE_INDEXING_TIMEOUT_SECS`). After that, the partial answer is returned and marked as `indexing`.

**`src/lsp/settle.rs`** decides how long `check` waits for diagnostics. Servers push them, return them on request, or both, and `src/lsp/diagnostics.rs` merges the two. What was pushed before the latest edit is not taken for its result. A warm server gets up to two seconds to report on an edited file. TypeScript servers that only push can never be `complete`, because they report in parts without saying which one is the last. A broken `tsconfig.json` or Pyright configuration, which the servers replace by defaults, makes the result `partial`.

**`src/daemon/server/compile.rs`** answers `check` for Rust with a run of `cargo check` that belongs to the daemon, without a language server. `rust-analyzer` lacks most compiler errors, such as those of the borrow checker, and only passes on some of what the compiler says. `src/daemon/cargo.rs` starts the run for the package of the file, or for the whole workspace if a directory is checked: all targets, the default features, and with `--keep-going`, so that the first error does not hide others. A result for a file names the package in its scope. Four things decide whether it is `complete`:

- **What the compiler says.** Errors with a location become diagnostics. For one in the code of a macro, that is the line that uses the macro, as when the compiler prints it, because nobody can correct `assert_eq!`. If the macro belongs to the package itself, it is the line in the macro, and the message names the one that uses it. Without a location, as from the linker, the result is `partial`. It also is if Cargo names any other reason for its failure than crates with errors, such as a build script or a compiler that crashed. If Cargo cannot start to check, as with a broken manifest, it is `unavailable`.
- **What the compiler has read.** The dependency information next to each compiled crate lists its source files. A file that is in none of them belongs to no crate, or is left out by a `cfg`, and is `partial`. For a directory, the client names its files, and one that is in no compiled crate and has no error itself is enough.
- **Errors in other files** of the package or its dependencies. They are counted, and make the result for a file without errors `partial`, because the compiler may have stopped before it got there.
- **Edits during the run.** If one of these files was modified after the start of the run, its content decides whether the check starts over, up to three times and not beyond the limit for loading a project. After that, the result is `stale`.

A request only uses a run that began after it. Concurrent requests for the same package and toolchain wait for each other instead of making Cargo queue up their runs, and share the next one. A run that takes longer than a request may wait goes on, because the crates it has compiled make the next one faster. It ends after ten minutes, or with the daemon.

`src/daemon/zig.rs` does the same for Zig, because `zls` leaves types to the compiler. `zig` only looks at code that something uses, so the file gets a companion that uses all of its public declarations and tests. `src/daemon/scripts/` runs PSScriptAnalyzer and ShellCheck for scripts, several at once, because their servers only check what is open in an editor.

Pyright and BasedPyright need more care. They analyze in slices, and after each one they publish diagnostics for every changed file. For files whose turn has not come yet, these are the old diagnostics under the new version. Only then do they announce by progress that they are not done. After such a report, `check` sends a request that no server knows. The error in return proves that an announcement would have arrived by now. If there is one, `check` waits for the end of the analysis.

`jdtls` does not say which version of a file a report is about, and looks at other files as they were at the last build. `src/lsp/java.rs` therefore lets it build first, and then report on the file. Files outside of the source folders of the build see none of its classes, so that only their syntax errors are kept and the result is `partial`. Files that change while it works on others end up in a queue, and a request can be answered before that. So after the changes, Callwake reports that a file was deleted that never existed, and waits until `jdtls` says that it has no errors in it, which it does in order. `clangd` first reports on an edited file with the old headers and then again. `src/lsp/clangd.rs` waits until it is idle and has answered one more request about the file, which it works on in order. Another thread reads the headers, so on a busy machine it can be idle before that has even begun. That only counts once it has said that it reads them, or after half a second. A header that is not found makes the result `partial`. It looks at most every five seconds whether `compile_commands.json`, `compile_flags.txt` or `.clangd` have changed, so Callwake looks itself and restarts it. And with `compile_flags.txt`, it takes every `.h` file for C, so Callwake tells it the command for these.

For Pyright and BasedPyright, files that the project does not include are libraries (`src/lsp/python.rs`). A change of one only counts five seconds after the last change of any library, and a new one may never be noticed. So a changed one is opened, which makes its content count at once, and the server is restarted after one was created or deleted. They also never report on a library that they got to know through an import before it was opened. If a library was asked for by itself and there is no report once the server has analyzed it, the server is restarted and gets this file first.

`gopls` runs `go list` when a file is added or removed, so `check` waits up to ten seconds for it. It reads files again by itself as well. If one disappears and comes back in between, it can keep an import for broken that is not, so it is restarted in that case.

The servers for the other languages each have their own way of being wrong, which their modules describe. What they have in common:

- **Silence.** Some say nothing about a file without errors, or about one that the project excludes. Dart is asked when its analysis is over, and whether it has sent the other things that it sends for each file it analyzes. Metals is made to compile after the last edit, and the file has to be in a compiled part of the build. For Swift, an empty answer is confirmed by a second one.
- **Errors elsewhere.** A compiler may stop before it gets to the file that was asked about. If a server works with one, and another file has errors, a file without any is `partial`.
- **A broken build.** Most servers go on with the last one that worked, or with none, and do not say so, or only in a message for an editor. Callwake reads these messages and the log, looks at the build file itself where there is nothing else, and names the problem.
- **Old reports.** After a change, a report may still be about the old code. Each module knows what comes after the last of these: an answer to a request that the server works on in order, the end of a compilation, or a second report.
- **A new start.** What a server cannot learn while it runs, such as a deleted file in Luau, makes Callwake start it again before the next request. A new server for Java, Kotlin or Scala waits until the old one has let go of its data.

`gopls` only reports a package that cannot be imported in the first file that imports it, and an import cycle in one package on the way. `src/lsp/go.rs` follows the imports to find the error that keeps a file from being compiled. It also asks for the report of the file itself, because `gopls` answers that truthfully for files that no package includes, about which it does not say anything otherwise.

Files are always read from disk. `src/daemon/sync.rs` compares the content of the requested file and of all other open documents with what the server has, because an edit can keep the size and the modification time. A file watcher reports changes of files that are not open. Some servers compare the time of a file, or its time and size, with what they know, and pass over a change that keeps them. Such a file is opened, so that they get its content. If the operating system drops some of them, or a directory disappears without its files being named, the server is replaced, because nobody knows what it missed. macOS may report the end of a directory before what had happened in it until then, so a file that is not on the disk anymore counts as deleted, whatever is reported last, and the end of the outermost directory tells what was below it. On Windows, `DirectoryWatcher` in `src/ipc/windows.rs` does this, because version 7 of the `notify` crate ignores dropped changes there. `tsserver` does not listen to these reports and has its own watchers, which on macOS ignore a change that keeps the modification time, so it is asked to read changed files again. For configuration files, it only has those watchers. It may cache an unfinished version of a file that `tsconfig.json` extends for as long as it runs, so an edited `tsconfig.json` or `jsconfig.json` restarts it. After an edit of another JSON file, `check` waits until half a second has passed, because `tsserver` gives no sign of having noticed. LSP can only transfer text, so a file that is not UTF-8 or contains a NUL byte is an error, and `check` on a directory skips it and is `partial`. If files change during a check, it starts over, up to three times and not beyond the limit for loading a project. After that, the result is `stale`. At most 128 documents stay open per server.

## Symbol lookup and impact

LSP requests take a position, but callers know names. `resolve_symbol` in `src/lsp/fuzzy.rs` finds the position in this order:

1. An occurrence in the line given by the caller.
2. A symbol the server reports for the document with exactly this name, the outermost one first.
3. A symbol whose qualified name ends with it, such as `(*Router).Match`.
4. Another occurrence in the code, declarations first. `src/lsp/masking.rs` hides comments and strings.
5. A symbol of the server that only differs in case.

"Fuzzy" means tolerant of case and qualification. There is no matching by edit distance, so a misspelled name is an error.

`impact` then requests all references to this position. The result is a flat list of direct references. `src/tools/impact.rs` puts production code before documentation, tests, examples and third-party code (`src/tools/path_filter.rs`), counts references per file and prints up to 30 of them. `src/tools/tsconfig.rs` adds a note if TypeScript projects next to the current one may hold further references.

`src/tools/callers.rs` builds the call graph from the same answers: it takes the references to a function, finds the innermost named symbol around each in the outline of its file, and asks again for those. It stops after a number of levels, at tests, and at functions that it has shown before.

`src/tools/find.rs` needs no file. Asking a server for the symbols of a workspace is no help, because most know only a part of it. Instead, the text of the source files decides which ones may define the name, and the outlines of those files from the language server decide which ones do.

`src/tools/unused.rs` works the other way round. It asks for the symbols of each file, and counts where their names occur in the code of the whole project. A name that only one thing has and that occurs nowhere else is unused. If several things share a name, the server says which one each place means, and a place that it does not know counts as a use of all of them. What only unused code uses is unused as well. Names in strings and in other kinds of files are left out, because something may call them by name, and so are entry points, overridden methods and functions with a decorator or annotation that registers them.

`src/tools/leftovers.rs` adds files that nothing imports, from the same graph as the dependents, and libraries that the manifest of a package lists but nothing names.

`src/tools/map.rs` describes a project from that graph alone, without a language server. `src/tools/several.rs` splits a list of names or files, and answers them one after the other.

## Dependents, changes and tests

No language server can be asked which files import another one, and a check of the whole project after each edit takes too long. `src/tools/dependents.rs` reads the source files instead and follows their imports, `use` and `mod`, package clauses and `#include`. For the languages that go by names instead of paths, `src/tools/links.rs` compares the names that a file offers with those that others mention. Where a language allows more than one reading, it takes all of them: a file too many costs time, and one too few would hide an error. In Java, Kotlin and C#, files of one package use each other without an import, so they are found by the names in them. A name that was just renamed or deleted leads nowhere, so `History` takes those that are gone since the last commit from git. Without git, all files that can see the package count. This list is only used to decide what to check or test. What is wrong always comes from a language server or compiler.

`src/tools/edits.rs` changes code for `rename`, `move`, `delete` and `check --fix`:

1. Edits that a language server proposes may only touch files of the project that still have the content that the server saw. For `rename`, each may only replace the old name by the new one. For `move`, each may only change a path or the name of a package or module.
2. The errors in these files and all that depend on them are recorded before and after the change.
3. If there are new ones, or the command is interrupted, all files get their old content back, except for those that somebody else has changed in the meantime.

`src/tools/move_file.rs` asks the server what a new path changes. Many do not answer that, so Callwake itself rewrites `#include` lines, the imports of Python (`src/tools/python_moves.rs`), and the paths in scripts and components (`src/tools/path_moves.rs`). `src/tools/delete.rs` asks for all uses of a symbol first and only goes on if there are none. It takes the comments, decorators and header declaration of the symbol along, and lists what is unused now.

`src/tools/imports.rs` corrects imports in two steps, first the missing ones and then those that nothing uses. The proposals come from the server, or from the suggestions of the Rust compiler, through `lsp/imports`. What a file contains apart from its imports has to stay the same. If there are several proposals for a name, the other files of the project decide, or nobody does.

`src/tools/undo.rs` keeps what each change has replaced, next to the statistics, and puts it back if the files are still as the change has left them.

`src/tools/changes.rs` reads from git what has changed, in a way that runs no program that the repository names. `src/tools/review.rs` compares the outlines before and after, and adds the uses, errors and tests.

`src/tools/affected.rs` picks the test files among the dependents, and the runner from the configuration of the package. It starts the runner itself, not a script of the project, and only in trusted ones. For Java, Kotlin, C and C++, `src/tools/build_tests.rs` uses the build of the project: Gradle or Maven, with the wrapper that comes with it if there is one, and CMake with `ctest`. C# has `dotnet test`. `src/tools/script_tests.rs` has the runners of the other languages.

`src/tools/guard.rs` answers the events of a coding agent. It remembers which files were edited since the last message of the user, checks them and their dependents when the agent wants to finish, and holds it back up to five times while there are errors that it has caused. What went wrong in the check itself never holds it back. `src/tools/before.rs` notes the errors that were there before the first edit of a file, and answers the attempt to read a huge file with its outline, once. With a message of the user, `src/tools/warm.rs` starts the servers early, because some take about half a minute.

## MCP server

`src/mcp/stdio.rs` handles newline-delimited JSON-RPC 2.0 without an MCP library. It offers nine tools and no resources or prompts. Some stand for more than one command, because every tool costs tokens in each request: `rename` without a symbol is `move`, `context` without a file is `find`, `impact` with a depth is `callers`, and `outline` of a directory is `map`.

- `initialize` is answered without contacting the daemon, so clients start quickly.
- Tool calls run concurrently, up to 16 at a time, and are answered as they finish. Everything else, such as `ping`, is answered at once. Only the loop writes to standard output, one complete line at a time.
- `notifications/cancelled` stops a tool call. When the client closes the input, calls in progress get up to two minutes to finish.
- A line that is not valid UTF-8 or JSON is answered with error `-32700`, and arguments of the wrong type with `-32602`. Neither ends the server.
- Tool results are the same text as on the command line, not JSON, to save tokens.
- The `tools/list` result has 2,110 characters, which is about 528 tokens at four characters per token. Tests enforce a limit of 2,120 characters. Options that are rarely needed work, but are not in the schema. Reports name them where they help.
- Nothing is written to standard error, because some clients never read it and the pipe would fill up.

## Local dashboard

`callwake ui` serves one HTML page, `src/ui/dashboard.html`, that is compiled into the binary. It is a separate foreground process and not part of the daemon. A minimal HTTP/1.1 server in `src/ui/mod.rs` binds to `127.0.0.1` and has these routes: `GET /`, `GET /api/stats`, `GET /api/status` and `POST /api/reset`. It checks the `Host` header and rejects cross-site resets.

The numbers come from a ledger in the user's data directory. `src/stats/storage.rs` appends each call to a journal and merges it into the ledger from time to time, so recording does not slow down a call.

## Limits of the design

- Accuracy, language support and memory use are those of the language server.
- The first call in a project is as slow as the server's own start.
- Memory is measured every five seconds. A server that grows faster than that can exceed the limits for a moment.
- A client whose toolchain or variables differ from those of others needs a language server of its own for the same project.
- The daemon serves a single user. There is no remote mode.
- `rename`, `move`, `delete`, `check --fix` and `undo` are the only commands that change code, and only when they are called.
- Dependents are found by reading imports. What is reached in another way, such as through reflection, is not among them.
