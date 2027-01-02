# Changelog

All notable changes to Callwake are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.3.0] - 2027-01-02

Thirteen more languages, and any other that has a language server. Every command was tried in a large project for each language, and the answers were compared with the compiler or official checker of 22 languages. That has shown mistakes in the languages from before as well, which are corrected below.

### Upgrading

- `callwake update` of 1.2.1 and older versions does not know how to check where a release comes from, and only compares checksums. From 1.3.0 on, it does both.

### Added

- **Dart and Flutter** with the server that comes with the language, **PHP** with `phpantom_lsp`, **Lua** with `lua-language-server`, **Luau** with `luau-lsp` and the types of Roblox, **Elixir** with `expert`, the official server, **Swift** with `sourcekit-lsp`, **Scala** with `metals`, and **Zig** with `zls` and the compiler.
- **Vue and Svelte**, together with the TypeScript around them: a component that uses a changed file is checked with it, and a rename goes through both.
- **Ruby** with `ruby-lsp`, which knows syntax and style, or with `sorbet` in projects that use it, which knows types. **PowerShell** with PowerShell Editor Services and PSScriptAnalyzer, and **Bash** with `bash-language-server` and ShellCheck.
- **Any other language**: `[languages.<name>]` in your own configuration names the files and the server. All commands then work as far as the server can do it. A repository cannot add one.
- `callwake install` and `setup` also set up **Gemini CLI, Cursor and VS Code** with the Copilot CLI.
- `callwake update` only installs a release with a signed proof that the workflow of this repository has built it on GitHub for this tag, and refuses it otherwise. No other program is needed for that.
- A clean answer says what was not looked for, if the server does not know types or a file switches its checks off: `[note: @ts-nocheck switches off the checks of this file]`. The MCP tool and the hooks say so as well.
- `callwake tests` knows `dart test`, `flutter test`, PHPUnit, Pest, busted, LuaUnit, `mix test`, `swift test`, `zig build test`, sbt, Scala CLI, Gradle and Maven for Scala, Minitest, RSpec, Pester and plain scripts. For C and C++, it also names test files without a CMake project.
- `callwake move` works out the new paths in Ruby, Lua, Luau, Zig, PowerShell, Bash, PHP, Vue and Svelte itself, and completes what the server for Scala leaves out.
- `scripts/truth-harness.mjs` covers 22 languages with new kinds of errors, and `--trace` shows all answers in order.

### Changed

- **Java is faster.** After the change of a class, the server only builds what is needed, and everything that depends on a file is checked at once. In a generated project with 303 classes, `check` of a file takes 0.3 s instead of 1.9 s, `check --dependents` 4.4 s instead of giving up after 45 s, and `rename` 13 s instead of 58 s.
- `callwake setup` lists everything that is missing at once, including programs that it needs itself, and waits for files that are still in use on Windows.
- The report of failed tests is shorter: it leaves out tests that pass, lines that say the same again and remarks of the runner.
- For Rust, only tests of crates that have some are named. `map` leaves out empty files.
- A check of a directory with scripts may take 45 seconds. Servers for Java and C# get more time to start.
- If a language server knows only a part of the project, the warning says what to look at. A server that is started again names the reason.
- Fewer needless new starts of a server while a compiler writes many files.
- Files that the project itself excludes are also counted for the dependents of a file, and not only for a directory.
- `INSTRUCTIONS` for MCP clients, the help texts and the skill name the new languages. The list of tools has not become longer.
- All documents describe this version: the configuration has a paragraph about each language, the security model names the new servers and what an update checks, and the architecture what the servers have in common.

### Fixed

Code that was called clean although the compiler rejects it:

- **Go:** a file that imports a package that does not exist or that closes an import cycle, which `gopls` only reports in one of the files concerned. A file that no package includes because of its build constraints, and files in `testdata` or in directories that start with `_`.
- **Go, Java and Kotlin:** a file that was changed but kept an old date, as some tools leave it.
- **Java:** a file that was asked about while its build was being loaded again. A build that is broken is named until it is corrected, which is noticed without a new start, also with Maven and several modules.
- **Kotlin:** a file outside of the source folders. A build that was broken at the start and corrected later is noticed.
- **C#:** files of a project that could not be loaded, or that refer to one, with both servers. Files that no project includes. `csharp-ls` is started again when a project file changes.
- **Python:** a file under `ignore` in the configuration of Pyright.
- **C and C++:** a header that changes together with the file that was asked about, within a second and with the same size.
- **All languages:** an error that was forgotten when its file was closed because too many were open, with servers that say everything only once. Errors were kept for a file that was deleted while it was open.

Other mistakes:

- `impact`, `rename` and `delete` in Rust with a broken `Cargo.toml` said that a name has no uses. They now say that they do not know.
- In C and C++, `impact` stopped at 1,000 uses and `rename` at 50 files, which are limits of `clangd`. If a file with errors may hide more uses, `impact` says so.
- A broken `go.mod` led to 20 to 45 seconds of waiting, and the old error stayed for a while after the correction. `gopls` also kept a package for missing after a cycle was removed. Errors were listed twice in checks of a directory.
- Kotlin lost its connection to Gradle now and then, and stayed without a build. It tries again.
- A new server for Java or Kotlin could start before the old one had let go of its data, and then knew nothing.
- On Linux, TypeScript servers noticed new and returned files a second late.
- JavaScript without `checkJs` was called clean without saying that only its syntax is checked.
- `move` of a Java class into a package that does not exist yet.
- On Windows, a very deep outline could end the program, because its main thread has little memory for that.
- On Windows, `callwake update` and `install.ps1` failed if a program from before the last update was still running, such as the MCP server of an editor that had stayed open. Each old version now keeps a file of its own until nothing uses it anymore.

## [1.2.1] - 2027-01-01

Corrects four mistakes, three of them on macOS, which reports changes of files out of order and sometimes twice. A test that failed now and then on GitHub has led to them.

### Fixed

- On macOS, a directory that was created and moved away at once could leave its files behind for the language server, which was told last that they had been created or changed. What is on the disk now decides, in whatever order the system reports it.
- If macOS reported the end of a directory before that of the directories in it, the language server was started again for no reason, and the next check took longer.
- On macOS, a check right after Callwake started to watch a project could in rare cases miss a change of another file that was made just before.
- `callwake undo` refused to take back a change if the clock of the computer had been set back since the one before it, or if more than ten changes were made in the same millisecond.

### Changed

- On macOS, a request waits for two signs that the system has reported everything, which takes about 12 ms longer each time.
- Tests no longer expect macOS to report changes in order, or reports to have arrived that are still on their way. Two of them had failed now and then. New tests go through all orders in which the changes of a directory can be reported, and no test looks for a new release on GitHub anymore.
- `docs/TESTING.md` has a new section about changes that are reported late or out of order, with what was measured before and after the corrections. The README, `ARCHITECTURE.md`, `docs/CONFIGURATION.md`, `llms.txt` and the website describe this version.

## [1.2.0] - 2027-01-01

Callwake now speaks up at the right moment: it offers an outline before a huge file is read, and only holds Claude Code back for errors that it has caused. It describes a project in a page, adds missing imports, takes changes back, finds files and libraries that nothing uses, and learns C# and Kotlin. The list of MCP tools has not become longer. Its answers were compared with the compilers of eight languages, which has shown most of the mistakes that are corrected below.

### Upgrading

- Run `callwake install --client claude --with-hook` again to add the new `PreToolUse` event to Claude Code.

### Added

- **`callwake map`**, or `outline` of a directory for MCP, describes a project in about a page: its languages, where it starts, and the files that others need most, with what these are for.
- **`callwake check --fix`**, or `fix` for the MCP tool, adds missing imports and removes unused ones. An import is only added if it is clear which one is meant, and new errors undo everything.
- **`callwake undo`** takes back the last rename, move, deletion or correction of imports, unless the files were changed since. The MCP tools `rename`, `delete` and `check` accept `undo`.
- **`callwake unused`** also lists files that nothing imports, and libraries in `package.json`, `Cargo.toml`, `pyproject.toml`, `requirements.txt` and `go.mod` that nothing names.
- **C#** with `roslyn-language-server` of Microsoft or `csharp-ls`, and **Kotlin** with `kotlin-lsp` of JetBrains. As with Java, only in trusted projects, because loading one runs its build. `callwake tests` knows `dotnet test`, and Gradle and Maven for Kotlin.
- `context`, `outline` and `find` take several names or files in one call. For MCP, separate them with commas.
- Before Claude Code reads a file with 500 lines or more as a whole, it gets the outline of it once, and can then read the lines that it needs, or everything after all.
- `docs/BENCHMARKS.md` compares three whole tasks that Claude Code did with and without Callwake.
- `docs/TESTING.md` describes how errors are written into files on purpose to compare the answers with those of real compilers, with the results and what they do not cover. `scripts/truth-harness.mjs` now also covers Go, Java, Kotlin, C# and C++, with 140 kinds of errors in all.
- The install scripts start `callwake setup`, which asks before it changes anything. `CALLWAKE_NO_SETUP=1` skips that.

### Changed

- Claude Code is only held back at the end for errors that its edits have caused. Those that were there before are counted, and you are told once.
- With the hooks of Claude Code, the server for every language starts when you send a message, and not only the one for Java.
- `callwake setup` asks for a directory when it is started in the home directory, instead of looking through everything in it.
- `callers` lists every line of a call and says when the answer is complete, and `rename` lists the changed lines instead of their number. In a test, agents had searched for both again to make sure.
- `check` on a directory leaves out Python files that the configuration of Pyright excludes, as `pyright -p .` does, and says how many there are.
- The modules of a Gradle or Maven build share one server, and so do C# projects that refer to each other without a solution. Each used to have one of its own, which did not notice changes in the others.
- `jdtls` 1.64 needs Java 25. `callwake setup` and `doctor` now ask for the version that the installed `jdtls` needs.
- Servers for C# also start if .NET comes from Homebrew or the install script of Microsoft and `DOTNET_ROOT` is not set.
- The install scripts find the latest release without the API of GitHub, which only answers 60 times per hour and network.
- If a language server cannot start, the reason includes what it has said itself.
- All documents were compared with what Callwake does now: the variables of the install scripts are described, the architecture and the forms for issues name all language servers, the security policy names `callwake update`, and the website shows the install scripts and current numbers.

### Fixed

- A Rust error in the code of a macro, such as `assert_eq!` with two types that cannot be compared, was reported in the file of Rust or of the library that defines the macro, and the check of the edited file was `partial`. It is now reported in the line that uses the macro.
- After a Java file was deleted, or a class in a file with another name was used, `check --dependents`, `review` and the hook at the end left out files in the same package that still used it, and could report that all was well.
- The first check of a Java file after another one was changed could still be about the old code.
- Changes of files outside of a project that it uses could go unnoticed: C and C++ headers, libraries in `extraPaths` of Pyright, and modules in the same `go.work`.
- A new, changed or deleted Python library in the project only counted after five seconds, or not at all. A check of a library after one of a file that imports it waited for 15 seconds and found nothing.
- With `compile_flags.txt`, a `.h` file of a C++ project was taken for C, and had an error that no compiler reports.
- After a change of `compile_commands.json`, `compile_flags.txt` or `.clangd`, checks still used the old options for some seconds.
- After an edit of a C or C++ file and one of its headers, a busy computer could get an answer that was still about the old header, without the new errors.
- On macOS, a check could miss a change of another file that was made just before, because the system reports changes late. Checks on macOS and Linux now wait until all of them are known.
- A Go file that was deleted and restored could be reported as missing until the server was restarted, and checks were often `partial` after a file was added.
- The type in `static Cart total()` was taken for a definition of `Cart`.

## [1.1.0] - 2026-12-30

Callwake now helps with a change from start to end: it finds code by its name, shows who calls it, moves files and deletes what nothing uses, and sums up everything before a commit. It runs the tests of Java, C and C++ projects, and Java no longer starts with a long wait.

### Upgrading

- `move` and `delete` change code, like `rename`. They only do so when they are called, and clients that ask before such tools run will ask for them. The MCP tool `rename` can now move a file, so look at your settings if you have allowed it for good.
- `check` no longer lists hints, such as an unused variable, but counts them. `--hints` brings them back.

### Added

- **`callwake review`** and the MCP tool `review` sum up what was changed since the last commit: which functions, how often they are used, whether a signature is different, errors in the changed files and all that depend on them, and which tests to run.
- **`callwake find`** shows where something is defined, with its code, from the name alone. For MCP, this is `context` without a file.
- **`callwake callers`** shows who calls a function, who calls those, and so on. For MCP, this is `impact` with `depth`.
- **`callwake move`** moves a file or gives it another name, and updates what imports it. New errors undo everything. For MCP, this is `rename` without a symbol.
- **`callwake delete`** and the MCP tool `delete` delete a function, type or constant with its comments. If something still uses it, they list the uses instead.
- **`callwake unused`** and the MCP tool `unused` list functions, types and constants that nothing uses, or only tests.
- `callwake tests --run` runs tests of Java with Gradle or Maven, and of C and C++ with CMake and `ctest`.
- `callwake check --hints`, and `hints` for the MCP tool.
- The MCP tools accept a place such as `src/cart.ts:12` as the file, like reports name it.

### Changed

- With the hooks of Claude Code, the server for Java starts when you send a message, not at the first check. In a Gradle project, that check took 0.6 s instead of 25 s.
- Agents have less to read. The nine MCP tools take about 529 tokens instead of 635 for six, because they are described in fewer words, and options that are rarely needed work without being listed. The skill has a third of its former length.
- The rules that `install --with-rules` adds are shorter and mention the new tools.
- A failed run of `callwake tests` leaves out the lines of a stack trace that belong to libraries.

### Fixed

- Headers (`.h`) of C++ projects without `compile_commands.json` were checked as Objective-C++, so that correct code was reported as an error, such as `BOOL` of Windows.

## [1.0.0] - 2026-12-28

Callwake no longer only reports. It keeps Claude Code from finishing while its edits leave errors behind, renames symbols and takes that back if something breaks, and runs only the tests that a change affects. Java, C and C++ join the languages, and one command sets up everything.

### Upgrading

- Run `callwake setup`, or `callwake install --client claude --with-hook`, once more to add the new hooks `UserPromptSubmit` and `Stop` to Claude Code. The one for edits stays as it is.
- `rename` is the first tool that changes code. Clients that ask before such tools run will ask for it.
- Java projects need to be in `trusted_workspaces`, because loading them runs their Gradle or Maven build. `callwake setup <directory> --trust` adds them.

### Added

- **A guard at the end.** When Claude Code wants to finish, `callwake hook --claude` checks all files that were changed since your last message, by edits or by commands, and all that depend on them. With errors, it has to go on, for at most five attempts. After that, or if it leaves an error on purpose, you are told how many are left.
- **`callwake rename`** and the MCP tool `rename` rename a symbol in the whole project. They check the changed files and all that depend on them, and restore every file if there are new errors. `--dry-run` only shows the places. Those in comments and strings are listed. A Java class takes its file along.
- **`callwake tests`** and the MCP tool `tests` name the tests that depend on changed files, and run only those with `--run`: Vitest, Jest, Mocha, Bun, Node.js, `pytest`, `go test` and `cargo test`. Running them needs a trusted workspace.
- **Java** with `jdtls` of the Eclipse Foundation, for Gradle and Maven projects that you trust.
- **C and C++** with `clangd`, with or without `compile_commands.json`.
- **`callwake setup`** looks at the languages of your projects, lists what is missing, asks, installs the language servers and sets up your clients. `clangd` and `jdtls` are downloaded from their makers and compared with checksums that are part of Callwake.
- `callwake check --dependents`, and `dependents` for the MCP tool, also check all files that import what is checked, directly or through others.
- `callwake doctor` shows Java and C++.

### Changed

- The MCP server has six tools instead of four. Their schema has 2,540 characters instead of 1,530.
- `callwake install --with-hook` sets up three events of Claude Code instead of one.
- `check` on a directory now includes its Java, C and C++ files. Without a server for them, the result is `partial` or `unavailable`.
- The rules that `install --with-rules` adds mention `rename` and `tests`.
- `callwake update` gives a slow disk three minutes instead of one to unpack the release.

### Fixed

- If the files of a language could not be checked at all, for example because its server is missing, Claude Code got the same message after every edit. It is now told once in a session.
- `.gradle`, where Gradle keeps its caches, is no longer searched for source files.

## [0.9.0] - 2026-12-28

TypeScript 7 works, and every check of a TypeScript project now says so if it was not made by the version of the project. Callwake also notices installed packages, and no longer leaves a language server running that keeps a processor busy.

### Upgrading

- `typescript-language-server` does not work with TypeScript 7, which `npm install -g typescript` installs now. If it is your only server, run `npm install -g @vtsls/language-server`, or `npm install -g typescript-language-server typescript@6`.

### Added

- `tsc` of TypeScript 7 or later is a built-in language server with the preset `tsc`. It comes first in projects that use version 7 and last in those with an older one. Without a TypeScript in the project, it is used if `vtsls` is not installed. An older `tsc` is passed over.
- The MCP tools `impact`, `context` and `outline` are marked as read-only (`readOnlyHint`), so that clients such as Claude Code can run several calls at once.
- The truth harness compares a TypeScript server of your choice with the compiler (`--typescript-server`).

### Changed

- The advice for a missing server depends on the version of TypeScript in the project.
- Checking a directory leaves out Python environments and caches whatever their name is (`pyvenv.cfg`, `CACHEDIR.TAG`), `.conda`, `.tox`, `.nox`, `site-packages` and Go modules in `vendor`. Such a directory can still be checked by its name.
- `callwake doctor` calls a missing server by its program instead of `binary '...'`.
- The workflow for the MCP registry uses a fixed version of `mcp-publisher` with a known checksum.
- `thiserror` is up to date.

### Fixed

- `check` in a trusted repository with several packages used the TypeScript that `vtsls` brings along instead of the one in the `node_modules` of the repository, and called the result `complete`. It now uses the version of the project.
- A check with another version of TypeScript than that of a trusted project was `complete`. It is `partial` and names both versions, as it already was for projects that are not trusted.
- Packages that were installed after a server had started were not noticed: never by Pyright and BasedPyright, and for some seconds not by TypeScript servers. The server is now replaced when the packages in `node_modules` or in the Python environment change.
- On Windows, a TypeScript server used a whole processor from the moment `node_modules` or the project was deleted, for example by `npm ci`, until it was replaced or stopped after 15 minutes. It is now stopped within seconds.
- On Windows, the project from which the daemon was started could not be deleted or moved until the daemon ended.
- `impact` and `context` could miss an edit made right before the call.
- Requests without parameters contained `"params": null`, which JSON-RPC does not allow. TypeScript 7 refused to shut down because of it.

## [0.8.0] - 2026-12-28

The first release of Callwake.

The project is now called Callwake. The command, the MCP server, `callwake.toml`, the directories for configuration and data, and the variables `CALLWAKE_*` have the new name.

A repository can no longer choose which programs run, and neither the daemon nor language servers see the secrets of your shell. [docs/SECURITY.md](docs/SECURITY.md) now names a test for every claim. The daemon that all of your shells and agents share no longer mixes up their environments, notices every change and replaces language servers that hang. For Rust, `check` now runs Cargo itself.

The dashboard now returns daemon status while it checks installed language servers in the background. Concurrent requests share one scan.

Claude Code can now check every file right after it has edited it, and the MCP server knows the version of the protocol without a handshake.

### Upgrading

- Nothing is taken over from a version with the old name. Run its `install --uninstall` first, move your `config.toml` to the new directory that `callwake doctor` shows, and then run `callwake install`.
- Building from source needs Rust 1.91 or newer.
- If you relied on language servers, the TypeScript version or the Python environment of your projects, add the projects to `trusted_workspaces` in your `config.toml`. [Configuration](docs/CONFIGURATION.md#trusted-workspaces) explains how. Until then, Callwake uses the servers on your `PATH`, and a check is `partial` if this can change its result.
- If a build script or private registry needs a token from the environment, add the name of the variable to `pass_env`.
- Entries of `allowlisted_binaries` have to be absolute paths. Relative ones are now an error.
- Run `callwake stop` after changing `config.toml`.
- If your language servers need more than three quarters of the memory of the machine, set `CALLWAKE_MAX_MEMORY_MB`.

### Added

- `trusted_workspaces` in `config.toml` lists the directories whose own tools may run, and `pass_env` further environment variables for language servers.
- `callwake doctor` names servers of the project that are not run, and mistakes in `config.toml` and `callwake.toml`. For each language, it shows which program runs for the current directory and where it was found, and whether the `callwake` on your `PATH` and the running daemon are the binary you called.
- `callwake hook` gives up after 40 seconds, says that there is no verdict and exits with 3. `--max-wait` changes the time.
- `callwake hook --claude` answers the `PostToolUse` hook of Claude Code, so that the model sees the status and the errors of a file right after its edit. The text of `callwake hook --file` never reached it. `callwake install --client claude --with-hook` sets it up, and `--uninstall` removes it.
- The MCP server supports version 2026-07-28 of the protocol, in which requests need no `initialize`, next to the earlier ones. It also tells clients what it is for (`instructions`), and reports every 5 seconds that a call is still running if the client asks for progress.
- `callwake doctor` names entries of `config.toml` without an effect, such as a misspelled key or a server that does not support the language, in JSON as `ignored_settings`.
- `context` says how many definitions it has left out after the first five, in JSON as `omitted_definitions`.
- The scope of a Rust file names the package that was compiled, in JSON as `scope.package`.
- `CALLWAKE_MAX_MEMORY_MB` limits the memory of all language servers together. The default is three quarters of the physical memory. Unused servers are stopped first, and if that is not enough, the largest one in use.
- `CALLWAKE_REQUEST_TIMEOUT_SECS` sets after how many seconds a call fails, 120 by default. Before, there was no limit for a call as a whole.
- `callwake status --json` contains `max_memory_bytes` and `request_timeout_secs`.
- Releases attest `SHA256SUMS.txt` as well as the archives, and the workflow verifies all attestations before it publishes a release. Releases made while the repository is private, such as this one, have no attestations, which GitHub only offers for public repositories.

### Changed

- All dependencies are up to date. This needs Rust 1.91 to build, and drops `instant`, which is no longer maintained.
- `callwake update` says that there is no public release, and how to update from a checkout, instead of blaming the connection.
- For Rust, `check` and `hook` run `cargo check --all-targets` for the package of the file, or for the workspace if you check a directory. They no longer need `rust-analyzer` or wait until it has loaded the project. Errors in packages that use the changed one are only found by checking a directory.
- Unknown keys in `callwake.toml` are errors that name the key and those expected. Before, a typing mistake was ignored. Checking a directory reads the file of every Rust package in it.
- The MCP server only agrees to versions of the protocol that it knows, and otherwise names the latest one with a handshake. Before, it agreed to any.
- `callwake install` keeps an entry that already starts `callwake mcp`, and otherwise only changes its command. Before, it dropped everything else, such as `env` or the absolute path of the binary.
- `check` and `hook` put messages on one line without the indentation and non-breaking spaces of the language server.
- `check` skips files above 16 MiB and links that leave the workspace, and is `partial` then.
- `impact` and `context` show the location but not the code of references and definitions outside of the workspace.
- Outside of a git repository, tools are only looked for in the project itself and no longer in the directories above it.
- Calls get a language server with the toolchain and the toolchain variables of the process that makes them. Before, all used those of the process that had started the daemon or the server. Calls with the same toolchain still share a server.
- Concurrent calls of a client share one connection to the daemon instead of opening one each.
- A linked worktree inside of the main checkout is no longer part of a check of the main checkout.
- The daemon looks at the memory use every 5 seconds instead of every 15.

### Fixed

- `check` could take the first report of Pyright after an edit, which still describes the previous version, for the final one if it arrived at just the wrong moment.
- `callwake install --dry-run` printed the whole file as changed if it was long, including anything secret in it. It now only shows the lines that change.
- `callwake install` failed if `mcp_servers` was an inline table in the configuration of Codex, and dropped the other settings of an inline `callwake` entry.
- Inline tables such as `security = { pass_env = ["A"] }` in `config.toml` were ignored. An `allowlisted_binaries` that is not a list is now an error.
- On Windows, a console window could appear for a moment when the daemon asked `rust-analyzer` for its version, or when `callwake install` created the shortcut.
- Depending on the sizes of the images in the icon, a build with the GNU toolchain on Windows did not start (error 14001).
- `install.sh` and `install.ps1` failed to replace a `callwake` that was running.
- `scripts/truth-harness.mjs` did not find `tsc` and `pyright` on Windows if npm had installed them, and reported missed errors if `tsc` and the language server had different default targets.
- Language servers that ask for the workspace folders get them, instead of an answer that means that there are none.
- A Rust file that no crate contains, or that a `cfg` leaves out, is `partial` whatever `rust-analyzer` says about it, and so is a directory with such a file. Each compiler error is listed once.
- On macOS, a deleted file could stay known to the language server if it had been changed just before.
- `callwake install` overwrote the backup of an earlier run and sorted the keys of JSON files. Backups are now kept, and `--uninstall` brings back the original bytes if nothing else has changed. It only deletes files that `install` has created.
- On Windows, changes were lost without notice if many files changed at once, and results could then describe old files. Of 3,000 changes in a test, 2,998 went missing.
- A renamed file was reported to the language server as changed instead of deleted, and files in a directory that was moved into the project or out of it were not reported at all.
- A language server that hung stayed in use, so that every further call timed out as well. It is now replaced, and so is one that no longer reads its input, for which calls used to wait without end.
- Cancelled calls, and those of a client that has ended, went on in the language server.
- `callwake stop` and updates made calls of other clients fail. They are now sent again to the next daemon.
- Edits in a worktree inside of the main checkout were reported to the language server of the main checkout.

### Security

- Language servers in `node_modules/.bin`, `.venv`, `venv` and `.conda` ran without being asked for, and so did those in directories of the workspace that are on `PATH`. They now need `trusted_workspaces`, and so do the TypeScript version and the Python interpreter of the project, which servers on `PATH` used to load, and a `cargo` in the workspace.
- The daemon and language servers inherited all environment variables, including tokens, keys, passwords and SSH variables. They now only get those known to be needed.
- The daemon accepted requests without a workspace and then read any file. It now rejects them.
- On Windows, a path or link to a network share could make Callwake sign in to a foreign server, and so could the `binary` in a `callwake.toml`. Such paths, and those of devices, are now rejected without being opened.
- A repository could name a link to a binary in `allowlisted_binaries`. The binary then started from the directory of the repository, where a launcher could find other files than its own.
- Without a home directory, Callwake took a `callwake-config.toml` in the current directory for the configuration of the user.
- Variables such as `VIRTUAL_ENV`, `PYTHONHOME` and `LD_LIBRARY_PATH` could make language servers load code from the workspace. Paths in an untrusted workspace are now removed from them.
- `impact` and `context` could quote files outside of the workspace, and `callwake.toml` or `tsconfig.json` could be links to files elsewhere.
- Files of any size were read into memory.
- On Linux and macOS, Callwake no longer uses a socket directory that it cannot make private.
- `cargo deny` bans libraries for network access, `cargo audit` runs as a CI job of its own, and workflows pin all actions to commits.

Earlier versions are not part of this repository.
