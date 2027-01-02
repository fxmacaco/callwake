# Configuration

Callwake works without a configuration file. Run `callwake doctor` to see which language servers it found and which paths it uses.

## Install scripts

`install.sh` and `install.ps1` download the latest release for your system, compare it with its checksum, and start `callwake setup`, which asks before it changes anything. These variables change that:

| Variable | Meaning |
| --- | --- |
| `CALLWAKE_INSTALL_DIR` | Directory for the binary, `~/.local/bin` on Linux and macOS and `%LOCALAPPDATA%\callwake` on Windows by default |
| `CALLWAKE_VERSION` | A certain release, such as `v1.3.0`, instead of the latest |
| `CALLWAKE_NO_SETUP=1` | Do not start `callwake setup` |

## Setup

```bash
callwake setup ~/code --dry-run   # only show what is missing
callwake setup ~/code             # show it, ask, and do it
```

`callwake setup` looks for source files in the given or the current directory, which may contain many projects. In your home directory, it asks for one instead. For each language, it shows the language server that Callwake uses, or how it would get one. Nothing happens before you agree to the list.

| Language server | Installed with |
| --- | --- |
| `tsc` or `vtsls`, `pyright` | `npm install -g` |
| `rust-analyzer` | `rustup component add` |
| `gopls` | `go install` |
| `clangd` 23.1.0 | Download of the official build from GitHub, for Windows, macOS and Linux on x86-64 |
| `jdtls` 1.64.0 | Download from the Eclipse Foundation. It needs Java 25 or later to run, but your projects may use an older one. |
| `roslyn-language-server` | `dotnet tool install`. It needs .NET 10. |
| `phpantom_lsp` 1.1.0, `lua-language-server` 3.19.4, `luau-lsp` 1.71.0 with the types of Roblox, `expert` 0.2.7 for Elixir | Download of the official build from GitHub, for Windows, macOS and Linux |
| PowerShell Editor Services 4.7.0, `shellcheck` 0.12.0 | Download from GitHub. The first needs Windows PowerShell or PowerShell 7. |
| `vtsls` with `@vue/typescript-plugin`, `svelte-language-server`, `bash-language-server` | `npm install -g` |
| `ruby-lsp`, `sorbet` | `gem install` |
| `metals` | `cs install metals`, with [Coursier](https://get-coursier.io) |
| `kotlin-lsp`, `dart`, `sourcekit-lsp`, `zls` | Not by Callwake. `dart` and `sourcekit-lsp` come with their languages, `zls` has to fit your version of Zig, and the [project page](https://github.com/Kotlin/kotlin-lsp) of `kotlin-lsp` has its downloads. |

Downloads are checked against SHA-256 digests that are part of Callwake, and end up in `~/.callwake/tools`. `CALLWAKE_TOOLS_DIR` names another directory. To remove them, stop the daemon with `callwake stop` and delete the directory. A server on your `PATH` always comes first. On Linux, `unzip` is needed for some of them.

It also sets up the clients it finds, like `callwake install --with-rules` and, for Claude Code, `--with-hook`.

| Option | Meaning |
| --- | --- |
| `--dry-run` | Only show the list |
| `--yes` | Do not ask, except for whether to trust the directory |
| `--trust` | Add the directory to [`trusted_workspaces`](#trusted-workspaces), which [some languages](#trusted-workspaces) need |
| `--no-clients` | Leave the configuration of clients alone |

## MCP clients

Callwake works with **any MCP-compatible coding agent or editor** over standard `stdio` MCP — including Grok Build, Claude Code, Codex, or any custom MCP client.

### Universal `stdio` setup

Add `callwake mcp` to your client's MCP server configuration:

```json
{
  "mcpServers": {
    "callwake": {
      "command": "callwake",
      "args": ["mcp"]
    }
  }
}
```

For TOML-based clients (`callwake install --print-config toml`):

```toml
[mcp_servers.callwake]
command = "callwake"
args = ["mcp"]
```

You can also print the JSON snippet with `callwake install --print-config json`. If the client does not inherit your `PATH`, use the absolute path of the binary as `command`.

### Automatic setup

For supported local config layouts, `callwake install` edits the client's configuration file in place and preserves all unrelated keys, their order and comments. Before each change, it saves a backup next to the file as `<file>.callwake.bak`, or `.callwake.bak.1` and so on, because existing backups are never overwritten.

```bash
# Show the planned changes without writing anything
callwake install --client claude --with-rules --dry-run

# Apply them
callwake install --client claude --with-rules

# Remove the server entry and the rules block
callwake install --client claude --uninstall --with-rules
```

| `--client` | MCP configuration | Rules file (`--with-rules`) |
| --- | --- | --- |
| `claude` | `~/.claude.json` | `~/.claude/CLAUDE.md` |
| `codex` | `~/.codex/config.toml` | `~/.codex/AGENTS.md` |
| `antigravity` | `~/.gemini/config/mcp_config.json` | `~/.gemini/GEMINI.md` |
| `gemini` (Gemini CLI) | `~/.gemini/settings.json` | `~/.gemini/GEMINI.md`, which both share |
| `cursor` | `~/.cursor/mcp.json` | None: Cursor only takes rules for all projects in its settings window |
| `vscode` (VS Code and the Copilot CLI) | `~/.copilot/mcp-config.json` | `~/.copilot/copilot-instructions.md` |
| `all` | All of the above | All of the above |

Without `--client`, `install` sets up those that it finds on your computer. VS Code may ask once whether you trust the server. A file with comments that are not valid JSON is left alone, and a message says so.

An entry that already starts `callwake mcp` stays as it is, for example one with the absolute path of the binary. `--with-hook` also sets up the [hooks of Claude Code](#claude-code). On Windows, `install` adds a shortcut for the dashboard to the Start menu, unless you add `--no-shortcut`.

`--uninstall` brings back the original bytes from the latest backup if nothing else in the file has changed since. Otherwise it only removes what Callwake has added and keeps your changes, after another backup. A file is only deleted if `install` has created it, which it records in `<file>.callwake.created`, and if it still has the same content.

`--with-rules` adds a short block, between `<!-- callwake:start -->` and `<!-- callwake:end -->`, that tells the agent when to use each tool.

## Post-edit hook

```bash
callwake hook --file src/lib.rs
```

The hook always prints one line with its status, followed by the errors of the file:

```text
[callwake] complete: no errors in src/lib.rs (only this file, compiled with package shop)
[callwake] complete: 1 error in src/lib.rs (only this file, compiled with package shop)
  L6:5 expected String, found u32
[callwake] partial: no verdict on src/app.ts (only this file): no answer within 40 s, run 'callwake check' on it later
[callwake] unavailable: notes.txt was not checked: unsupported language for path: notes.txt
```

It exits with 0 for `complete`, even if there are errors, with 3 for `partial` and `stale`, and with 1 for `unavailable`. That includes files in unsupported languages, so limit the hook to source files if your client treats code 1 as a failure. Up to 0.7.1, the hook printed nothing and exited with 0 in all of these cases except errors.

After 40 seconds without an answer, the hook says that there is no verdict and exits with 3. `--max-wait <SECONDS>` (1 to 600) changes that, for example if your client gives up earlier.

### Claude Code

Claude Code only passes the output of a `PostToolUse` hook on to the model if it is a JSON answer. `callwake hook --claude` gives that answer: it reads the event from the standard input, checks the edited file and returns the same text as above as `additionalContext`. Set it up with:

```bash
callwake install --client claude --with-hook
```

This adds the server entry and the following to `~/.claude/settings.json`. `--dry-run` shows the change first, and `--uninstall` takes it back. Run it again after an update from version 1.1.0 or older to add the new events.

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Read|Edit|Write",
        "hooks": [
          { "type": "command", "command": "callwake", "args": ["hook", "--claude"], "timeout": 10 }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "Edit|Write",
        "hooks": [
          {
            "type": "command",
            "command": "callwake",
            "args": ["hook", "--claude"],
            "timeout": 60
          }
        ]
      }
    ],
    "UserPromptSubmit": [
      {
        "hooks": [
          { "type": "command", "command": "callwake", "args": ["hook", "--claude"], "timeout": 10 }
        ]
      }
    ],
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "callwake",
            "args": ["hook", "--claude", "--max-wait", "90"],
            "timeout": 120
          }
        ]
      }
    ]
  }
}
```

`PreToolUse` does two things:

- When a file with 500 lines or more is about to be read as a whole, Claude Code gets its outline instead, with the lines of every symbol. This happens once for each file in a session. If it asks again, it gets the file. It can always read a part of a file. To turn this off, remove `Read` from the matcher.
- Before the first edit of a file, the errors in it and in what depends on it are noted. An edit waits for this for up to 4 seconds.

`PostToolUse` reports on each edited file. `UserPromptSubmit` notes that new work begins, and starts the language servers. `Stop` is the guard at the end:

- It checks all files that were changed since your last message, by edits or by commands, and all files that depend on them.
- If there are errors that were not there before, Claude Code cannot finish yet and gets the list. If it finishes again without changing anything, you are told how many are left, and they are not brought up again in this session.
- Errors that were there before are only counted, and you are told once. Without a look at a file before its first edit, for example because the language server was still loading, all of its errors count as new.
- After five attempts it may finish, and a message tells you how many errors are left.
- Only errors count. If something could not be checked, for example because a server is missing, it finishes, and you are told once why.
- To know what was edited, Callwake keeps the paths of these files next to the statistics, for seven days after the last use of a session.

- With `args`, Claude Code starts the program itself instead of a shell. If it does not find `callwake`, use the absolute path as `command`.
- Files in other languages are skipped without a word. Everything else gets an answer, also if nothing could be checked. If that has the same reason for all files of a language, such as a missing server, it is only said once in a session.
- It exits with 0 whatever the status is, because Claude Code ignores the answer otherwise. With 1, the event was none of these four.
- The file has to be in the workspace of the current directory or of the directory that the session was started in (`CLAUDE_PROJECT_DIR`). Otherwise, the answer is that it is outside of the project.
- Reports above 8,000 characters are cut and say so.
- `timeout` has to be longer than `--max-wait`.
- For Rust, every edit runs `cargo check` and with it the build scripts of the project. See [what is not covered](SECURITY.md#not-covered) before you use the hook in repositories that you do not trust.

## Language servers

| Language | Servers, in order of preference | Workspace root |
| --- | --- | --- |
| TypeScript, JavaScript | `vtsls`, `tsc`, `typescript-language-server` | `tsconfig.json`, `jsconfig.json`, `package.json` |
| Python | `basedpyright`, `pyright` | `pyproject.toml`, `pyrightconfig.json` |
| Rust | `rust-analyzer`, and `cargo` for `check` | `Cargo.toml` |
| Go | `gopls` | `go.mod` |
| Java | `jdtls` | `settings.gradle`, `build.gradle` (also with `.kts`), `pom.xml`, `.classpath` |
| Kotlin | `kotlin-lsp` (or `intellij-server`) | `settings.gradle`, `build.gradle` (also with `.kts`), `pom.xml` |
| C# | `roslyn-language-server`, `csharp-ls` | `*.sln`, `*.slnx`, or else `*.csproj` |
| C, C++ | `clangd` | `compile_commands.json`, `compile_flags.txt`, `.clangd`, or else `CMakeLists.txt`, `Makefile`, `meson.build` |
| Dart, Flutter | `dart` | `pubspec.yaml` |
| PHP | `phpantom_lsp` | `composer.json` |
| Vue | `vtsls` or `typescript-language-server`, with `@vue/typescript-plugin` | Like TypeScript |
| Svelte | `svelteserver` of `svelte-language-server` | Like TypeScript |
| Lua | `lua-language-server` | `.luarc.json`, `.luarc.jsonc`, or else `*.rockspec` |
| Luau, Roblox | `luau-lsp` | `*.project.json`, or else `.luaurc`, `wally.toml` |
| Elixir | `expert` | `mix.exs` |
| Swift | `sourcekit-lsp` | `Package.swift`, `buildServer.json` |
| Zig | `zls`, and `zig` for `check` | `build.zig`, or else `build.zig.zon` |
| Scala | `metals` | `build.sbt`, `build.mill`, `project.scala` and other builds |
| Ruby | `sorbet` in projects that have `sorbet/config`, otherwise `ruby-lsp` | `Gemfile`, or else `*.gemspec`, `Rakefile` |
| PowerShell | PowerShell Editor Services, with its PSScriptAnalyzer for `check` | The repository |
| Bash | `bash-language-server`, and `shellcheck` for `check` | The repository |
| [Any other](#other-languages) | The one that you name | The files that you name |

`tsc` is a language server since TypeScript 7, and older versions of it are passed over. The version in the `node_modules` of the project decides about the order: `tsc` comes first if it is 7 or later, and last if it is older. `vtsls` brings a TypeScript of its own. `typescript-language-server` needs an installed one before version 7: `npm install -g typescript-language-server typescript@6`.

**Java.** `jdtls` runs the Gradle or Maven build of a project to find its source folders and libraries, so Callwake only starts it in a [trusted workspace](#trusted-workspaces). The first time can take minutes, because libraries are downloaded. Until then, checks are `partial`. What it knows about a project is kept next to the logs, and deleted 30 days after the last use. Like in Eclipse and VS Code, it compiles to `target` (Maven) or `bin` (Gradle) in the project, so `bin/` belongs in `.gitignore`. Versions of `jdtls` before 1.64 run on Java 21. Files outside of the source folders of the build are `partial`, and only their syntax is checked. A build file that was changed counts at once, and one that is broken is named until it is corrected.

**Kotlin and C#.** Loading a project runs its build, Gradle or Maven for Kotlin and MSBuild for C#, so Callwake only starts these servers in a [trusted workspace](#trusted-workspaces). `kotlin-lsp` is an alpha version of JetBrains. Its download has the program `intellij-server` in the directory `bin`, and Callwake finds it under both names if its directory is on your `PATH`. Without a Gradle or Maven build, or if that fails, checks are `partial`, because the server then finds no errors at all, and `impact` or `rename` say so instead of answering. Its index takes 0.3 to 0.5 GB of disk space even for a small project. It is kept next to the logs, and deleted 30 days after the last use. The first check of a project may take a minute. As in Java, files outside of the source folders are `partial`. So are files that no C# project includes, for example because of `<Compile Remove="…" />`, and those of a project that could not be loaded or that refer to one. A C# server loads the solution of a project. If there are several, `dotnet.defaultSolution` in `.vscode/settings.json` names the one that counts.

**C and C++.** `clangd` takes the options of the compiler from `compile_commands.json`, which CMake writes with `-DCMAKE_EXPORT_COMPILE_COMMANDS=ON`, or from `compile_flags.txt`. Without them, it guesses. If nothing says which language a `.h` file is in, it is C++, unless there is only C in the project. A result is `partial` if a header is not found. In a trusted workspace, it asks the compilers on your `PATH` for their headers. `clangd` keeps an index in `.cache/clangd` next to `compile_commands.json`. Without that file, `impact` and `rename` look for the name in all C and C++ files of the project first.

**Vue and Svelte.** Vue has no server of its own here: a plugin teaches the TypeScript server about its components, so that both know each other. `callwake setup` installs it, or `npm install -g @vue/typescript-plugin`. The plugin runs as part of that server, so components are only checked in a [trusted workspace](#trusted-workspaces). `tsc` of TypeScript 7 cannot load it. Svelte has a server, and TypeScript files next to its components are checked with the same kind of plugin in trusted workspaces.

**Go.** An error that keeps a file from being compiled, such as an import that cannot be found or an import cycle, is shown for every file that it concerns, and not only where `gopls` reports it. A file that no package includes because of its build constraints, such as `//go:build special`, was not checked and is `partial`.

**Dart and PHP.** Flutter needs nothing else than its own `dart`. Plugins of the analyzer only run in trusted workspaces. Files that `analysis_options.yaml` excludes are not analyzed. In PHP, `check` finds wrong types of arguments, unknown names and mistakes in the syntax. To move a class, `composer.json` has to say in its PSR-4 rules where the namespace is.

**Lua and Luau.** For Roblox, `callwake setup` also gets the types of its API, and `*.project.json` of Rojo tells where a module is. Lua has few types of its own, so much is only found with annotations such as `---@param net integer`. Modules that `require` names and that do not exist are reported by Callwake itself, because the server says nothing about them.

**Elixir, Scala and Swift.** Their servers compile the project, so they only start in a [trusted workspace](#trusted-workspaces), and the first check of a project takes a minute or more. `expert` builds a part of itself for your version of Elixir at its first start, which needs the internet. `metals` writes to `.metals`, `.bloop` and `project/metals.sbt`, which belong in `.gitignore`, and needs about 3 GB of memory. As long as another file has errors, a file without any may be `partial`, because the compiler may not have got to it. Swift needs 6.1 or later. A file that belongs to no target of `Package.swift` is `partial`, which Callwake can tell since Swift 6.2, and uses of a name in other files are only known once the package was built. `callwake rename` does not work for Elixir, because its server cannot do it.

**Zig.** The errors come from the compiler, because `zls` leaves types to it. It only looks at code that something uses, so Callwake also lets it compile the tests and public declarations of the files in question, without running them. Private or generic functions that nothing uses stay unchecked, and a clean result says so. The build itself (`build.zig`) only runs in a [trusted workspace](#trusted-workspaces). Without it, `check` is `partial`.

**Ruby, PowerShell and Bash.** These have no compiler that knows the types. `check` finds mistakes in the syntax, and what RuboCop, PSScriptAnalyzer or ShellCheck finds, and says so after a clean result. In a Ruby project with [Sorbet](https://sorbet.org), types are checked as well, as far as the `# typed:` mark of a file allows it. A file that Sorbet leaves out is `partial`, and `rename` and `impact` name the places in code that it does not check. `callwake rename` does not work for PowerShell, because its server only renames within one file.

Callwake looks for a server in this order:

1. In a [trusted workspace](#trusted-workspaces): `.venv`, `venv` or `.conda` (Python) and `node_modules/.bin` (Python, TypeScript, JavaScript) in the project, then in its parent directories up to the root of the git repository. Outside of git, only in the project itself.
2. The `PATH` of the CLI command or MCP server that sends the request.
3. The `PATH` the daemon was started with.
4. The directory of [`callwake setup`](#setup).

A server in a trusted project is used even if a preferred one is on `PATH`, unless your configuration names a preset. `callwake doctor` shows which program runs for each language in the current directory and where it was found, and which servers of an untrusted project are left alone. It also names the `callwake` on your `PATH` and the binary of the running daemon if they are not the one you called.

Each workspace is identified by its nearest manifest and its language, so packages in a monorepo get their own server, and so do the worktrees of a repository. The modules of a Gradle or Maven build share one, and so do C# projects that refer to each other, even without a solution. A worktree inside of the main checkout, for example in `worktrees/feature`, is not part of a check of the main checkout. TypeScript and JavaScript share one. The search for a manifest stops at the root of the git repository. A server is restarted when the git branch changes or its process exits, a TypeScript server also when a `tsconfig.json` or `jsconfig.json` changes, one for C and C++ when the options of the compiler change, and one for TypeScript, JavaScript or Python when packages are installed or removed.

Files outside of the workspace count as well if it uses them: in the same checkout, for example a header next to a C++ project or a library named in `extraPaths` of Pyright, and the other modules of a `go.work`. Without git, these are only the directories that the manifest names.

### Global configuration

Location: `%APPDATA%\callwake\config.toml` on Windows, `$XDG_CONFIG_HOME/callwake/config.toml` or `~/.config/callwake/config.toml` elsewhere. `callwake doctor` prints it. If none of these variables holds an absolute path, there is no global configuration.

```toml
# Preferred server per language: typescript, python, rust, go, java, kotlin, csharp, cpp, dart,
# php, svelte, lua, luau, elixir, swift, zig, scala, ruby, powershell or bash.
# "typescript" also covers JavaScript and Vue, and "cpp" covers C.
[presets]
python = "pyright"

[security]
# Directories whose own tools may run.
trusted_workspaces = ["/home/me/work", "/home/me/oss/callwake"]
# Further environment variables for language servers.
pass_env = ["DATABASE_URL"]
# Absolute paths that a repository configuration is allowed to select.
allowlisted_binaries = ["/opt/custom/lsp-server"]
```

Run `callwake stop` after changing the file, so that language servers start again with the new settings. `callwake doctor` names entries without an effect, such as a misspelled key.

### Other languages

Callwake works with any language that has a language server. Describe it in the global configuration:

```toml
[languages.gleam]
extensions = ["gleam"]
command = ["gleam", "lsp"]
manifests = ["gleam.toml"]
line_comment = "//"
install_hint = "https://gleam.run/getting-started/installing"
reports_before_answers = true
```

All commands then work for these files as far as the server can do it, and every change is checked and taken back in the same way. `callwake doctor` shows whether the server was found.

| Key | Meaning |
| --- | --- |
| `extensions` | The last parts of file names. Needed, and not those of a built-in language. |
| `command` | The program, by its name or an absolute path, and its arguments. Needed. |
| `manifests` | Files in the root directory of a project, such as `gleam.toml`. Without any, the repository is the project. |
| `line_comment`, `block_comment` | What comments look like, such as `"#"` or `["/*", "*/"]`. Several starts of a line comment are a list. |
| `language_id` | The name of the language for the server, if it is not that of the table |
| `initialization_options`, `settings` | Tables that are passed on to the server |
| `install_hint` | What to tell you if the program is missing |
| `runs_project_code` | `false` if the server never runs code of a project, such as a build script. Otherwise it only starts in a [trusted workspace](#trusted-workspaces). |
| `reports_before_answers` | `true` if the server has reported all errors by the time it answers the next question, as those do that compile first |

The last one decides what silence means. Many servers can be asked for the errors of a file, and nothing has to be set for them. Others only send them at some point, and some say nothing at all about a file without errors. Callwake cannot know whether such a server is done, so `check` stays `partial`. With `reports_before_answers`, silence counts as clean, but not while other files have errors, because a compiler may have stopped there. If the server does not repeat an old error after an edit, it is started again, because it may have forgotten to take it back.

Only your own configuration can add a language. A `callwake.toml` in a repository cannot, because it would name a program to run.

### Trusted workspaces

Programs that come with a project, such as `node_modules/.bin/vtsls` or `.venv/bin/basedpyright`, can do anything your account can. Callwake only runs them, and lets language servers use the TypeScript version and Python environment of the project, if the project is in `trusted_workspaces`. An entry is an absolute path and covers everything below it. If it is only a package of a repository, tools of the rest of the repository stay unused. On Windows, write it in single quotes: `'C:\Users\me\work'`.

Without that, Callwake uses the servers on your `PATH`. The result of `check` is `partial` if it would differ, and says why:

- The project has a Python environment. Its packages were not used, so an import of one of them looks like an error.
- The project has another version of TypeScript than the server.

If the only server is one of the project, the error names it.

Two more things only happen in a trusted workspace. `callwake tests --run` runs tests. And projects are only loaded there if their server runs the build of a project, which can be any program: in Java, Kotlin, C#, Elixir, Scala, Swift, Zig and Ruby, for the components of Vue, and in [other languages](#other-languages) unless you say that theirs does not. `callwake setup <directory> --trust` adds a directory to the list.

### Environment variables

Language servers get the variables they are known to need, such as `PATH`, `HOME`, proxies without a password, and those of Cargo, Go, Node.js, Python and C compilers. Everything else is left out, above all names that contain `TOKEN`, `SECRET`, `PASSW`, `KEY`, `AUTH` or `SSH`. Paths in a workspace that is not trusted are removed from most of the others. If a build script or a private registry needs one of them, list its name in `pass_env`. `src/environment.rs` has the whole list.

Variables about toolchains, such as `VIRTUAL_ENV`, `PYTHONPATH`, `RUSTFLAGS` and `GOOS`, and those in `pass_env` come from the process that calls Callwake. If they differ between two shells, or if their `PATH` leads to another `python`, `node`, `cargo` or language server, each gets a language server of its own for the same project.

All others, such as `HOME`, proxies and `CALLWAKE_*`, are those the daemon was started with. To change one, run `callwake stop`, and the next call starts a new daemon.

### Repository configuration

A `callwake.toml` next to the project manifest can select a built-in server:

```toml
[servers.python]
preset = "basedpyright"
```

It can also set `binary` to an absolute path, but only one listed in your global `allowlisted_binaries`. Anything else is rejected. A binary named like a built-in server is started with that server's default arguments. [SECURITY.md](SECURITY.md#repository-configuration) explains why.

## References

`callwake impact <file> <symbol>` prints the number of references in each file, followed by the references themselves. Production code comes first. Files in directories such as `docs`, `docs_src`, `tests`, `examples`, `benches`, `fixtures`, `vendor` and `node_modules`, test files next to the code, and files outside the workspace follow.

| CLI option | MCP argument | Meaning |
| --- | --- | --- |
| `--summary-only` | `summary_only` | Only the number of references per file |
| `--path-filter <pattern>` | `path_filter` | Keep only matching files |
| `--exclude <pattern>` | `exclude` | Leave out matching files |
| `--limit <n>` | `limit` | Reference lines to print, 30 by default and at most 500 |
| `--offset <n>` | `offset` | Reference lines to skip |
| `--line <n>` | `file` with a line, such as `src/cart.ts:12`, or `line_hint` | Line of the symbol, if its name occurs more than once |

Several patterns are separated by commas. The CLI options can also be repeated, and the MCP arguments accept arrays. Patterns ignore case and apply to paths within the workspace:

- `docs_src` matches every path that contains it.
- `fastapi/` or `src/router` matches paths that start with it, or that contain it at the start of a directory or file name.
- `*.py`, `src/**/*.ts` or `docs*/` is a glob. `*` stays within one directory and `**` does not. A matching directory includes everything in it.

```bash
callwake impact fastapi/encoders.py jsonable_encoder --exclude docs_src,tests
```

Without `--line`, Callwake picks the outermost declaration with that name in the file, or else its first use in the code. Names in comments and strings are ignored.

TypeScript servers load the nearest `tsconfig.json`. If it has an empty `files` list or project references, and there are other `tsconfig.*.json` files next to it, a note at the end names those files, because references in their projects may be missing.

## Dependents

`callwake check <path> --dependents` also checks all files that import what is checked, directly or through others. The MCP argument is `dependents`. Callwake finds them by reading the imports of the source files, without a language server. In Java, Kotlin and C#, where files of a package need no import, names that you have renamed or deleted since the last commit count as well. Outside of a git repository, all files that can see the package are checked instead. The status names how many there are:

```text
[status: complete | scope: 3 of 3 files, which are src/price.ts and all that depend on it]
```

## Correct imports

```bash
callwake check src --fix
```

```text
Changed imports of src/cart.ts:
  + price from './price'
  - rate from './price'
[status: complete | no new errors in 2 files: the changed ones and all that depend on them]
No diagnostics.
[status: complete | scope: 4 of 4 files in src]
```

Adds imports of names that are missing, and removes those that nothing uses, in the given file or directory. The language server or compiler proposes them, and Callwake makes sure that nothing but imports changes. If a name can come from several places, the one that most other files of the project use is taken. If that does not decide it, the choices are listed and nothing is added. New errors undo everything. The MCP argument is `fix`.

## Undo

```bash
callwake undo --dry-run
callwake undo
```

```text
Taken back: correct imports
  src/cart.ts
```

Takes back the last change that `rename`, `move`, `delete` or `check --fix` has made in the project, then the one before it, and so on. If one of the files was changed since, nothing happens, so that no work is lost. Callwake keeps the last 10 changes of each project for 7 days, with the old text of the files, next to the statistics on your disk. The MCP tools `rename`, `delete` and `check` do the same with `undo`.

## Rename

```bash
callwake rename src/price.ts price total --dry-run
callwake rename src/price.ts price total
```

The language server finds the places, and Callwake makes sure that nothing but the name changes, and only in files of the project. Then it checks these files and all that depend on them. If there are errors that were not there before, every file gets its old content back:

```text
Not renamed: price -> total would have led to 3 new errors, so all files are as before.
[error] src/cart.ts:1:10 (2440) Import declaration conflicts with local declaration of 'total'.
[error] src/cart.ts:1:10 (2395) Individual declarations in merged declaration 'total' must be all exported or all local.
[error] src/cart.ts:3:14 (2395) Individual declarations in merged declaration 'total' must be all exported or all local.
[status: undone]
```

A Java class takes its file along. Elixir and PowerShell have no server that can rename, and say so. Places in comments and strings are listed, but not changed. `--line` picks one of several symbols with the same name. The command exits with 1 if nothing was renamed, and with 3 if it was but not everything could be checked.

## Move a file

```bash
callwake move src/price.ts src/tax/price.ts --dry-run
callwake move src/price.ts src/tax/price.ts
```

```text
Moved src/price.ts -> src/tax/price.ts, and changed 1 place in 1 file.
  src/cart.ts (1)
[status: complete | no new errors in 4 files: the changed ones and all that depend on them]
```

The target is a new path or a directory, and missing directories are created. Imports in other files and in the moved one are updated, and `#include` lines in C and C++. New errors undo everything, as with `rename`. An existing file is never replaced. Files that are not source code but name the old path, such as `CMakeLists.txt` or a README, are listed and not changed. To rename a Java class with its file, use `rename`.

Where no server knows how, Callwake works out the new paths itself and lets the check decide: `require` and `import` in Ruby, Lua, Luau, Zig, PowerShell and Bash, and the paths in components of Vue and Svelte. In PHP, a class also gets the namespace of its new place. In Rust, moving a file to another directory also needs other `mod` lines, which `rust-analyzer` does not write, so such a move is usually taken back.

## Delete a function

```bash
callwake delete src/price.ts rate
```

```text
Not deleted: fn rate is still used in 1 place:
  src/price.ts:3  return net * (1 + rate());
[status: still used, nothing was changed]
```

Without any uses, the function, type or constant is deleted together with its comments and decorators, and in C and C++ with its declaration in the header. The report lists what nothing uses anymore after that. Methods that override or implement another one are refused, because they can be called through it. So are values whose computation may do something.

## Review of your changes

```bash
callwake review                 # everything since the last commit, with new files
callwake review src --base main # what a branch has changed in a directory
```

```text
Changes in 1 file:
src/price.ts
  removed oldRate
  changed fn rate (L6-L8), used once

No diagnostics.
[status: complete | scope: 4 of 4 files: the changed ones and all that depend on them]

Tests that depend on src/price.ts:
  src/cart.test.ts
Run: npx vitest run src/cart.test.ts
[status: not run | 1 file, for changes in src/price.ts]
```

This needs `git`. `--run` also runs the tests, in a [trusted workspace](#trusted-workspaces). Nothing is changed or committed. As with `check`, errors in the code do not change the exit code. It is 1 if a test failed.

## Find by name

```bash
callwake find Cart.total
callwake find total --path src/shop
```

```text
src/cart.ts:L6-L8  method in Cart
  total(): number {
    return this.items.reduce((sum, net) => sum + price(net), 0);
  }
```

Shows the code of up to three definitions and the places of up to 20. `--lines` changes how much code is shown, 80 lines by default. If nothing has the name, similar ones are listed.

Several names in one call are answered one after the other: `callwake find Cart.total Price`. The same goes for `callwake context src/cart.ts total items` and `callwake outline src/cart.ts src/price.ts`. For MCP, separate them with commas.

## Map of a project

```bash
callwake map
```

```text
shop: 4 source files, 20 lines (typescript 4)
Files by directory: src 4
Not imported by others, so it may start here:
  src/main.ts (3 lines)
Most used files, with what others mention most:
  src/cart.ts (9 lines, used by 1)
    class Cart
  src/price.ts (7 lines, used by 1)
    fn price, fn rate
```

Needs no language server. For MCP, this is `outline` with a directory as the `file`.

## Callers

```bash
callwake callers src/price.ts rate
```

```text
Callers of 'rate' (src/price.ts:6):
  price  src/price.ts:3
    total  src/cart.ts:7
      checkout  src/checkout.ts:4 ...
      and 1 test
Callers of lines that end with ... were not looked for.
[status: complete | every call that the language server knows]
```

Three levels are shown by default, and up to eight with `--depth`. A function that calls several times is listed once with all lines, such as `src/cart.ts:7,12`. The status is missing if something could not be determined, and a note says what.

## Unused code

```bash
callwake unused
callwake unused src/shop
```

```text
Nothing imports these files:
  src/legacy.ts (1 line)
Nothing names these libraries:
  package.json:7  left-pad
Nothing uses these:
  src/checkout.ts:3-5  fn checkout
Only tests, benchmarks or examples use these:
  src/cart.ts:3-9  class Cart
  src/cart.ts:6-8  method total
Names not looked at: 1 that are also in strings or configuration.
[status: complete | 4 files]
```

Uses are searched in the whole project, also if you name a directory. The list is meant to be read, and nothing is deleted. `public` marks what other projects may use. Not listed are entry points such as `main`, methods that override others, functions that a decorator or annotation registers, names that also occur in strings or configuration, and common names that several things share. Without `complete`, there was not enough time for everything, so name a directory.

Files are listed if no other one imports them, nothing in the project mentions their name, and they are no entry point, test or configuration. Libraries come from `package.json`, `Cargo.toml`, `pyproject.toml`, `requirements.txt` and `go.mod`. One is listed if neither the code nor a script or configuration names it. Some are needed without being named, so look before you remove one.

## Affected tests

```bash
callwake tests src/price.ts         # only name them
callwake tests src/price.ts --run   # run them
```

Lists the test files that depend on the given files, and the command that runs only those: Vitest, Jest, Mocha, Bun or Node.js for TypeScript and JavaScript, `pytest`, `go test` for the affected packages, `cargo test` for the affected crates, Gradle or Maven for Java and Kotlin, with the wrapper of the project if it has one, and `dotnet test` for C#. The others run with what is usual for them: `dart test` or `flutter test`, PHPUnit or Pest, `busted` or LuaUnit, `mix test`, `swift test`, `zig build test`, sbt, Scala CLI, Gradle or Maven for Scala, Minitest or RSpec, and Pester with PowerShell 7. A test in Bash is a script, and runs by itself. For C and C++, Callwake builds the affected test programs of a CMake project and runs them with `ctest`. That needs a build directory that CMake has already configured. Without one, the test files are only named, as for languages that you have added.

With `--run`, Callwake runs them for up to 110 seconds and shows only the failures. Tests are programs of the project, so this needs a [trusted workspace](#trusted-workspaces). The exit code is 1 if a test failed and 3 if some could not be run.

## Daemon

The daemon starts on the first call. You can also control it directly:

```bash
callwake status           # or: callwake daemon --status
callwake stop             # or: callwake daemon --stop
```

`callwake status` lists the warm language servers with the memory they use, including their child processes.

Some servers need up to half a minute to load a project. With the [hooks of Claude Code](#claude-code), they are started when you send a message, for the project that the session worked on last or that the message names, so that they are ready for the first check.

`callwake check` waits up to 2 seconds for the server to report on an edited file, and longer if Pyright or BasedPyright announces that it is still analyzing. For Rust, the daemon runs `cargo check --all-targets` for the package of the file, up to the limit for loading a project, and no language server is needed. The scope names the package, such as `file src/lib.rs only, compiled with package shop`: packages that use it are not checked. If the run takes longer, the result is `partial`, and the run goes on so that the next call is faster.

An error in the code of a macro, such as `assert_eq!` with two types that cannot be compared, is reported in the line that uses the macro. If the macro belongs to the package itself, it is reported in the macro, and the message names the line that uses it.

For a directory, it checks every source file, for at most 45 seconds. A result that ran out of time is `partial`. Rust files are checked together, one compiler run per Cargo workspace, and the result is only `complete` if each of them belongs to a crate that compiled or has an error itself. If files are left out, because they are not UTF-8 text, are larger than 16 MiB or are links that leave the workspace, the result is `partial` and says why. Checking such a file by itself is an error.

Files that the project itself leaves out do not count for a check of their directory, as with its own checker, and the scope says how many there are: `3 of 3 files in src, without 2 files that the project excludes`. These are:

- Python files that `include`, `exclude` or `ignore` in `pyrightconfig.json` or `[tool.pyright]` leave out,
- Dart files that `exclude` in `analysis_options.yaml` names,
- Go files in `testdata`, those with a name or directory that starts with `_` or `.`, and those that no package includes because of their build constraints.

If you name such a file, or a directory with nothing else in it, it is checked as far as the server can do it. Where it says nothing about the file, the result is `partial`.

Hints, such as an unused variable, are only counted. `--hints` lists them, and the MCP argument is `hints`.

### Status of a check

Every result of `check` ends with its status and scope, such as `[status: partial | scope: 41 of 43 files in src | skipped 2 non-UTF-8/binary files]`. With `--json`, they are in `status`, `reason` and `scope`.

If nothing was found, a line above it names what was not looked for, however complete the result is. With `--json`, it is in `limits`:

```text
No diagnostics.
[note: @ts-nocheck switches off the checks of this file]
[status: complete | scope: file src/old.ts only]
```

There is such a note for Ruby without Sorbet, PowerShell, Bash and Zig, for JavaScript in a project without `checkJs`, and for files that switch off their checks: with `// @ts-nocheck`, `# type: ignore` at the top of a Python file, `--!nocheck` in Luau, or `---@diagnostic disable` in Lua.

| Status | Meaning | Exit code |
| --- | --- | ---: |
| `complete` | The whole scope was checked in its current state. Without errors, it is clean. | 0 |
| `partial` | Some of the scope was not checked, or not to the end | 3 |
| `stale` | The result may describe an earlier state of the files | 3 |
| `unavailable` | Nothing was checked | 1 |

Other reasons for `partial`:

- The configuration is broken, for example `tsconfig.json` extends a file that does not exist. The language servers fall back to defaults that hide errors.
- A Rust file has no errors, but other files of its package or a dependency do. The compiler may have stopped before it got to the file.
- No crate of the package contains a Rust file, or a `cfg` leaves it out on this platform.
- The project has a TypeScript version or a Python environment of its own that was not used, because it is not a [trusted workspace](#trusted-workspaces).
- The project is trusted, but no installed language server can run its version of TypeScript.
- The Rust compiler crashes or reports an error without a location, or a build script fails, even if there are other errors.
- The language server only reports in parts, like TypeScript servers without `tsserver` requests.
- A Java or Kotlin file is outside of the source folders of its project, no C# project, Swift target, Go package or compiled part of a Scala build includes the file, or a header of a C or C++ file was not found.
- The build is broken, for example `go.mod`, `mix.exs` or a Gradle file, or it was changed and the server has not loaded it again yet.
- The configuration switches off all diagnostics, such as `diagnostics.enable` in `.luarc.json`.
- The packages of the project are not installed, without which the templates of Vue and Svelte are not checked.
- The server says that something is wrong, in a message that is meant for an editor.

### Loading a project

A language server that was just started knows only part of the project, so the first requests wait until it has loaded everything they depend on: up to 30 seconds for Rust, Ruby, Zig and languages that you have added, 20 for Go, C, C++, Dart, PHP, Lua and PowerShell, 45 for Java, Kotlin, Elixir, Scala and Swift, 40 for C# and 15 for the others. A directory of scripts gets 45 seconds. Set `CALLWAKE_INDEXING_TIMEOUT_SECS` (1 to 600) in the environment of the process that starts the daemon to change the limit for all languages. Requests to a loaded server do not wait.

If the limit passes, the result of `check` is `partial`. `impact`, `callers`, `find`, `unused`, `context` and `outline` return what the server knows so far, followed by:

```text
[warning: the language server does not know the whole project yet, so results may be incomplete; retry in a moment, and look at the build files if that does not help]
```

With `--json`, the result contains `"indexing": true` and the warning goes to standard error.

| Exit code | Meaning |
| --- | --- |
| 0 | Complete result, even if it is empty or lists errors |
| 1 | Error, or a check that is `unavailable` |
| 2 | Invalid arguments |
| 3 | Incomplete result: a `partial` or `stale` check, or a server that is still indexing |

On Linux and macOS, the daemon runs in its own session and shuts down cleanly on `SIGTERM`, `SIGINT` and `SIGHUP`.

These limits apply:

| Limit | Value |
| --- | --- |
| Warm language servers | 6, least recently used is evicted (`CALLWAKE_MAX_SERVERS`) |
| Open documents per language server | 128, least recently used is closed |
| Size of a file | 16 MiB, larger ones are not read |
| Diagnostics for files outside the workspace | 64 files |
| Reference lines per `impact` call | 500 |
| Symbols listed by `outline` | 200, innermost are omitted first |
| Time for `find`, `callers`, `review` and `unused` | 40 to 45 seconds, then the result says what is missing |
| Idle shutdown | 15 minutes (`CALLWAKE_IDLE_TIMEOUT_SECS`) |
| Memory per language server | 2 GiB (4 GiB for Kotlin) including its child processes, then the server is stopped once it is unused |
| Memory of all language servers | Three quarters of the physical memory (`CALLWAKE_MAX_MEMORY_MB`, at least 256) |
| Time per request | 120 seconds (`CALLWAKE_REQUEST_TIMEOUT_SECS`, 1 to 3600) |
| Silence of a language server | 5 seconds if everyone who waited for it has given up, otherwise half of the time per request, then it counts as hung and is replaced |

Each package of a monorepo takes one language server per language. If you work on more than six at a time, set `CALLWAKE_MAX_SERVERS` (1 to 64) in the environment of the process that starts the daemon, for example the MCP client, and run `callwake stop` once.

If all language servers together exceed their memory limit, unused ones are stopped first, starting with the least recently used. If that is not enough, the largest one in use is stopped as well. Its requests fail with an error that names the limit. No other limit stops a server while it works on a request, unless it is hung.

A request that takes too long fails with an error that contains `timed out`. If the language server is the reason, it is replaced once it has been silent for five seconds. If the new one hangs as well, it gets half of the time per request, because it may just be slow. `CALLWAKE_REQUEST_TIMEOUT_SECS` applies to the process that has it in its environment. The daemon uses the value it was started with for others, and to tell when a server is hung. If you raise `CALLWAKE_INDEXING_TIMEOUT_SECS` above 30 seconds, requests by default get 90 seconds more than that.

## Updates

If you built Callwake from a checkout, update the checkout and run `cargo install --path . --locked` in it again. Stop the daemon with `callwake stop` first.

`callwake update` downloads the latest GitHub release for your platform, makes sure that it was built from this repository on GitHub, compares it with `SHA256SUMS.txt`, stops the daemon and replaces the binary. Without a valid proof of its origin, nothing is installed. [What is checked](SECURITY.md#releases). It needs `curl` and `tar`, which Windows, macOS and most Linux distributions include. Restart connected MCP clients afterwards so they load the new version. Binaries installed with Homebrew are left alone.

On Windows the previous binary stays as `callwake.exe.old` until the next time Callwake starts. If a program from before the update still runs it, such as the MCP server of an open editor, it stays until that has ended. Another update then uses `callwake.exe.old2`, and so on up to ten.

`callwake doctor` and `callwake ui` check for a new release at most once every 24 hours and mention it if there is one. Set `CALLWAKE_NO_UPDATE_CHECK=1` to disable this check. No other command looks for updates.

## Stats and dashboard

```bash
callwake stats                      # totals in the terminal
callwake stats --json               # the full ledger
callwake stats --reset              # delete all recorded calls and baselines
callwake ui --port 4747 --no-open   # port 0 picks a free port
callwake ui --browser               # a browser tab instead of a window of its own
```

The ledger keeps running totals and the last 50 calls. New calls are first appended to `stats.json.pending` next to it and merged into the ledger from time to time, so read the numbers with `callwake stats --json` instead of opening the file.

- **Client** comes from the `clientInfo.name` any MCP client sends on `initialize` or with each request, or from environment variables and parent processes. Known aliases normalize cleanly (for example Grok Build, Claude Code, and Codex), while any other MCP client name is preserved verbatim. Set `CALLWAKE_CLIENT` to choose the label yourself.
- **Tokens saved** covers `outline` and `context` only. It is the size of the file minus the size of the output, divided by 4. A call that returns more than the file counts as zero.
- **Time saved** needs a baseline. `callwake bench` times the CLI checker once for the workspace: such as `cargo check`, `tsc --noEmit`, `pyright`, `go vet` or `dart analyze`. Each later `check` or `hook` call in that workspace is credited with that time minus its own duration; other tools are not counted toward time saved.

## Files

| | Windows | macOS | Linux |
| --- | --- | --- | --- |
| Ledger | `%LOCALAPPDATA%\callwake\stats.json` | `~/Library/Application Support/callwake/stats.json` | `$XDG_DATA_HOME/callwake/stats.json` or `~/.local/share/callwake/stats.json` |
| Logs | `%LOCALAPPDATA%\callwake\logs` | `$XDG_CACHE_HOME/callwake/logs` or `~/.cache/callwake/logs` | Same as macOS |
| Edits of Claude Code sessions | `sessions` next to the ledger | Same | Same |
| Data of `jdtls` (that of other servers is next to it, such as `kotlin-lsp`) | `%LOCALAPPDATA%\callwake\jdtls` | `$XDG_CACHE_HOME/callwake/jdtls` or `~/.cache/callwake/jdtls` | Same as macOS |
| Installed language servers | `~\.callwake\tools` | `~/.callwake/tools` | Same as macOS |
| Update check | `%LOCALAPPDATA%\callwake\update-check.json` | `$XDG_CACHE_HOME/callwake/update-check.json` or `~/.cache/callwake/update-check.json` | Same as macOS |

`CALLWAKE_STATS_PATH` overrides the ledger location.
