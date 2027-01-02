<img src="assets/callwake-avatar.png" width="112" height="112" alt="Callwake cursor with a blue and violet trail">

# Callwake

*Trace a symbol from definition to use.*

Which files call this function? Where is its return type defined? Callwake keeps language servers running between queries so your editor or coding agent can look up references, types and diagnostics as you work. It renames symbols, moves files and deletes unused code, and takes that back if it breaks something. It reviews your changes before a commit, runs only the tests that they affect, and does not let Claude Code finish while its edits leave errors behind. A single Rust binary provides the CLI, daemon and MCP server for [23 languages](#supported-language-servers), from TypeScript, Python, Rust, Java and C++ to PHP, Dart, Swift, Lua and Bash, and for any other that has a language server.

The dashboard shows daemon status while it discovers installed language servers in the background. The CLI command is `callwake`.

<img src="site/media/callwake-comparison.gif" width="100%" alt="After an edit in fastapi, callwake check on the edited file takes 0.56 s and pyright on the whole package 3.77 s: 6.7× faster. Two questions about fastapi and hono take 2,615 tokens instead of 48,514: 18.6× fewer.">

## Install Callwake

On Windows, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/fxmacaco/callwake/main/install.ps1 | iex
```

On macOS and Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/fxmacaco/callwake/main/install.sh | sh
```

Both download the binary of the latest [release](https://github.com/fxmacaco/callwake/releases) for x86-64 or ARM and verify its checksum. Then they start `callwake setup`, which looks at the languages of your projects, lists what is missing, and asks before it installs language servers and adds Callwake to Claude Code, Codex, Antigravity, Gemini CLI, Cursor or VS Code. Run it again at any time, in the directory with your projects:

```bash
callwake setup
```

`--dry-run` only shows the list. Later, `callwake doctor` shows what runs, and `callwake update` installs new versions. [Variables of the install scripts](docs/CONFIGURATION.md#install-scripts) choose another directory or version, or leave out the setup.

To build Callwake yourself, run `cargo install --path . --locked` in a checkout, and again after updating it.

## New in 1.3

- **13 more languages**: Dart with Flutter, PHP, Vue, Svelte, Lua, Luau for Roblox, Elixir, Swift, PowerShell, Bash, Zig, Scala, and Ruby with or without Sorbet.
- **Any other language**: name its language server [in your configuration](docs/CONFIGURATION.md#other-languages), and every command works for it as far as the server can do it.
- **Faster Java.** In a plugin with 303 classes, checking everything that depends on a file takes 4.4 s instead of 45 s without a complete answer, and a single file 0.3 s instead of 1.9 s.
- **Gemini CLI, Cursor and VS Code** are set up by `callwake install`, like Claude Code, Codex and Antigravity.
- **`callwake update`** only installs a release that was built from this repository on GitHub, and proves that by its signature.
- **Fewer wrong answers.** A large project in every language and about two thousand planted errors have shown more cases in which broken code was called clean, also in the languages from before. All are corrected.

The list of MCP tools has not become longer. If you use the hooks of Claude Code, run `callwake install --client claude --with-hook` once after updating from 1.1 or earlier. [The changelog](CHANGELOG.md) has everything.

## Measure performance

| Question | Without Callwake | With Callwake | |
| --- | ---: | ---: | ---: |
| Did my edit break it? | 3.77 s (`pyright`, whole package) | **0.56 s** (`check`, edited file) | 6.7× faster |
| What is in this file? | 37,399 tokens (`cat`) | **2,042 tokens** (`outline`) | 18.3× fewer |
| Who uses `match`? | 11,115 tokens (`git grep`) | **573 tokens** (`impact`) | 19.4× fewer |

Measured on fastapi and hono with a warm daemon. [How, and what the numbers leave out](docs/BENCHMARKS.md#the-comparison-in-the-readme).

Whole tasks gain less, because an agent also has to read and write code. In a small test with Claude Code, it needed 49% fewer tokens for a rename and 35% fewer to list callers, but only 8% fewer to explain how something works. [The test and its limits](docs/BENCHMARKS.md#whole-tasks-with-and-without-callwake).

Run `callwake bench` in your project to compare your checker with a warm daemon. When comparing times, check the scope of each result: a single-file diagnostic and a whole-project check cover different work. See [benchmark methodology](docs/BENCHMARKS.md) for example commands.

## MCP server

Callwake works with any MCP client that supports stdio, with protocol versions from 2024-11-05 to 2026-07-28. Add it to the client's configuration:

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

`callwake install --print-config json` prints this snippet, and `toml` prints it for TOML clients. `callwake install --dry-run` previews automatic setup for Claude Code, Codex, Antigravity, Gemini CLI, Cursor and VS Code, and `callwake install` applies it and keeps a `.callwake.bak` backup of each file it changes, from which `--uninstall` restores the original. With `--client claude --with-hook`, Claude Code also gets the errors of every file it edits right after the edit, and an outline before it reads a huge file. See [docs/CONFIGURATION.md](docs/CONFIGURATION.md).

| Tool | Returns |
| --- | --- |
| `check` | Diagnostics for a file or directory, errors first, up to 20, and whether the result is complete. With `fix`, corrects the imports first |
| `impact` | References to a symbol, counted per file with production code first, then up to 30 call sites (more with `limit` and `offset`). With `depth`, a tree of who calls it |
| `rename` | Renames a symbol in the whole project, or without one, moves a file and updates what imports it. Checks everything that depends on it, and undoes it if that leads to new errors |
| `delete` | Deletes a function or type that nothing uses, or lists its users |
| `tests` | The tests that depend on changed files and the command that runs only them, or its failures with `run` |
| `review` | What the uncommitted changes do: changed functions and their users, new errors, and the tests to run |
| `unused` | Functions, types, constants, files and libraries that nothing uses |
| `context` | Type signature, documentation and definition of a symbol. Without a file, finds it by its name and shows its code |
| `outline` | Symbols in a file with their line ranges. For a directory, a map of the project |

`rename`, `delete` and `check` with `fix` can be taken back with `undo`. `context` and `outline` take several names or files at once.

### No finish with errors

With `callwake setup`, or `callwake install --client claude --with-hook`, Claude Code learns about the errors in a file right after each edit. When it wants to finish, Callwake checks all files that it changed *and those that depend on them*. If there are errors that were not there before, it has to go on, and gets the list:

```text
[callwake] Not finished yet: 1 error in files that you changed or that depend on them.
src/cart.ts
  L12:9 Property 'total' does not exist on type 'Price'.
```

After five attempts it may finish, and you are told what is left. [How it works](docs/CONFIGURATION.md#claude-code).

The list of these tools takes about 528 tokens, less than in 1.0.0, which could do half as much.

## CLI

Each tool is also a command, and `move`, `find`, `callers`, `map` and `undo` are commands of their own:

```bash
callwake check src/router.ts
callwake check src/router.ts --dependents
callwake check src --fix
callwake impact src/router.ts match --summary-only
callwake rename src/router.ts match lookup
callwake move src/router.ts src/http/router.ts
callwake delete src/router.ts oldMatch
callwake undo
callwake map
callwake tests src/router.ts --run
callwake review
callwake find Router.match
callwake callers src/router.ts match
callwake unused src
callwake context src/router.ts match
callwake outline src/router.ts
```

| Command | Purpose |
| --- | --- |
| `callwake setup` | Install the language servers that your projects need, and set up your clients |
| `callwake doctor` | Show which programs run and where they were found, and daemon health |
| `callwake status` | Show the running daemon, its language servers and their memory use |
| `callwake stop` | Stop the daemon |
| `callwake hook --file <path>` | Post-edit check, states its status and lists errors |
| `callwake hook --claude` | The same as a hook of Claude Code, which also keeps it from finishing with errors |
| `callwake bench` | Compare your own checker with a warm daemon |
| `callwake stats` | Time and token totals in the terminal |
| `callwake ui` | The same totals in a local dashboard (`127.0.0.1:4747`) |
| `callwake update` | Install the latest release, after checking that it was built from this repository, or only look for one with `--check` |

### What a result covers

Every answer of `check` and `hook` states its status and scope. Only `complete` without errors means clean, and only for the scope it names:

```text
No diagnostics.
[status: complete | scope: file src/router.ts only]
```

Some languages have no compiler that knows the types, and some files switch their checks off. Then a clean answer has one more line with what was not looked for, such as `[note: @ts-nocheck switches off the checks of this file]`.

| Status | Meaning | Exit code |
| --- | --- | ---: |
| `complete` | The whole scope was checked in its current state. It may still list errors. | 0 |
| `partial` | Some of the scope was not checked, or not to the end | 3 |
| `stale` | The result may describe an earlier state of the files | 3 |
| `unavailable` | Nothing was checked, for example because no language server is installed | 1 |

### Compared with real compilers

An answer that calls broken code clean would be worse than none. To look for these, errors are written into files on purpose: Callwake is asked at once, and then the compiler of the language says whether there really was one.

| Errors written into | Kinds or number | Missed by Callwake | False alarms |
| --- | --- | ---: | ---: |
| Small projects in 22 languages | @KINDS@ kinds, each at least twice | 0 | 0 |
| Copies of five real projects in Python, Java, Rust and C++ | 147, of which the compilers reject 125 | 0 | 0 |

Besides that, every command was tried in a large generated project for each language, with up to 300 files. This does not prove that there are no mistakes: each of these tests has found some. All are corrected. [How it works, and what it does not cover](docs/TESTING.md).

There is no telemetry. Calls are recorded locally in JSON, and the dashboard binds only to `127.0.0.1`. `doctor` and `ui` look for a new release at most once a day; set `CALLWAKE_NO_UPDATE_CHECK=1` to turn that off.

## Supported language servers

| Language | Servers, in order of preference |
| --- | --- |
| TypeScript, JavaScript | `vtsls`, `tsc` of TypeScript 7, `typescript-language-server` |
| Python | `basedpyright`, `pyright` |
| Rust | `rust-analyzer`, and `cargo` for `check` |
| Go | `gopls` |
| Java | `jdtls`, only in [trusted](docs/CONFIGURATION.md#trusted-workspaces) projects, because it runs their Gradle or Maven build |
| Kotlin | `kotlin-lsp` of JetBrains, which is still an alpha version, only in trusted projects |
| C# | `roslyn-language-server` of Microsoft, `csharp-ls`, only in trusted projects |
| C, C++ | `clangd` |
| Dart, Flutter | `dart`, which comes with the language |
| PHP | `phpantom_lsp` |
| Vue | The TypeScript server with the plugin of Vue, only in trusted projects |
| Svelte | `svelte-language-server` |
| Lua | `lua-language-server` |
| Luau, Roblox | `luau-lsp` |
| Elixir | `expert`, the official server, only in trusted projects |
| Swift | `sourcekit-lsp`, which comes with the language, only in trusted projects |
| Scala | `metals`, only in trusted projects |
| Zig | `zls`, and `zig` for `check`, completely only in trusted projects |
| Ruby | `sorbet` if the project uses it, otherwise `ruby-lsp`, which only knows syntax and style, only in trusted projects |
| PowerShell | PowerShell Editor Services, and PSScriptAnalyzer for `check`, which do not know types |
| Bash | `bash-language-server`, and `shellcheck` for `check` |
| [Any other](docs/CONFIGURATION.md#other-languages) | The one that you name in your configuration |

Each language with its limits is described in [the configuration](docs/CONFIGURATION.md#language-servers). If a project uses TypeScript 7, `tsc` is asked first, because the other two cannot run that version.

Callwake uses the servers on your `PATH` and those that `callwake setup` has installed. Those that come with a project (`.venv`, `node_modules/.bin`) only run once you have added it to [`trusted_workspaces`](docs/CONFIGURATION.md#trusted-workspaces), because a repository could ship anything under these names.

## Trade-offs

- **It needs an installed language server**, or the compiler for `check` on Rust and Zig. Callwake has no parser or type checker of its own.
- **Not every server can do everything.** PowerShell and Elixir cannot be renamed, and for Ruby without Sorbet, PowerShell and Bash, nobody checks types. Callwake says so instead of guessing.
- **The first call is cold.** It loads the project: 3.52 s on FastAPI and 13.38 s on ripgrep with 0.7.0 on Windows 11 ([one run each](docs/BENCHMARKS.md#command-line-unchanged-files)). `rust-analyzer` took about 1.5 GB of memory for ripgrep, measured with 0.1.0. Up to six language servers stay warm (`CALLWAKE_MAX_SERVERS`), and idle ones exit after 15 minutes (`CALLWAKE_IDLE_TIMEOUT_SECS`).
- **A file is not the project.** `check` on a file says nothing about the files that use it. Use `--dependents`, check a directory, or run the project's own checker and tests before you finish.
- **Dependents are found by their imports.** Code that is reached in another way, such as through reflection or a name in a configuration file, is not among them.
- **Dead code is a suggestion.** `unused` leaves out names that also occur in strings, configuration or as an entry point, and says how many. What other projects use, it cannot know, so it marks what is public.
- **It only changes code when told to.** `rename`, `move`, `delete`, `undo` and `check --fix` are the only commands that do, and never by themselves. All others are read-only.

## Documentation

| Read | To |
| --- | --- |
| [Configuration](docs/CONFIGURATION.md) | Choose language servers, set up clients, tune limits |
| [Benchmarks](docs/BENCHMARKS.md) | See how the numbers above were measured, and measure them yourself |
| [Testing](docs/TESTING.md) | See how answers are compared with those of real compilers |
| [Architecture](ARCHITECTURE.md) | Learn how the CLI, daemon and MCP server fit together |
| [Agent skill](skills/callwake/SKILL.md) | Teach a coding agent when to call which tool |
| [AGENTS.md](AGENTS.md) | Work on this repository, as an agent or a person |
| [Contributing](CONTRIBUTING.md) | Send a pull request |
| [Security policy](SECURITY.md) | Report a vulnerability, or read the [threat model](docs/SECURITY.md) with a test for every claim |
| [Changelog](CHANGELOG.md) | See what changed |

## License

[MIT](LICENSE)
