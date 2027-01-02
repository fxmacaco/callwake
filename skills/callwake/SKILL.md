---
name: callwake
description: Errors, references, callers, types and outlines from a warm language server, safe rename, move and delete, corrected imports, and only the affected tests. Use after editing TypeScript, JavaScript, Vue, Svelte, Python, Rust, Go, Java, Kotlin, Scala, C#, C, C++, Swift, PHP, Ruby, Dart, Elixir, Lua, Luau, Zig, Bash or PowerShell code, before a commit or a change of something that others use, and before reading a large source file.
license: MIT
compatibility: Requires the callwake binary and a language server for the project's language. `callwake doctor` shows what is missing.
metadata:
  repository: https://github.com/fxmacaco/callwake
---

# Callwake

A background daemon keeps language servers running, so only the first call loads the project. Use the MCP tools if they are there, and the commands otherwise.

| Situation | Command | MCP tool |
| --- | --- | --- |
| You edited a file | `callwake check <file>` | `check` |
| Imports are missing or unused | `callwake check <path> --fix` | `check` with `fix` |
| You changed what other files use | `callwake check <file> --dependents` | `check` with `dependents` |
| You are about to change a symbol | `callwake impact <file> <symbol>` | `impact` |
| You want to know how code is reached | `callwake callers <file> <symbol>` | `impact` with `depth` |
| You know a name, but not where it is | `callwake find <name>` | `context` without `file` |
| You need the type or definition of a name in a file | `callwake context <file> <symbol>` | `context` |
| You do not know the project yet | `callwake map` | `outline` of a directory |
| You are about to read a large file | `callwake outline <file>` | `outline` |
| Rename a symbol | `callwake rename <file> <symbol> <new-name>` | `rename` |
| Move or rename a file | `callwake move <from> <to>` | `rename` without `symbol` |
| Delete a function or type | `callwake delete <file> <symbol>` | `delete` |
| Take back the last of these changes | `callwake undo` | `rename`, `delete` or `check` with `undo` |
| Run the tests that a change can break | `callwake tests <files> --run` | `tests` with `run` |
| You are about to commit | `callwake review` | `review` |
| Look for dead code | `callwake unused [path]` | `unused` |
| Results are missing or a call fails | `callwake doctor` | |

Keep using text search for strings, comments, configuration and other languages. Run the project's own build and tests before you finish.

## Rules that prevent wrong conclusions

1. **Only `status: complete` without errors means clean**, and only for the scope it names. `check` exits with 0 even if it found errors, so read its output. On `partial`, read the reason and repeat the call if something is still loading. Repeat it on `stale`. On `unavailable`, nothing was checked: run `callwake doctor` or the project's own checker.
2. **A warning about indexing means incomplete.** Do not take such a result for "no references".
3. **Work inside the project, and save first.** Callwake reads files from disk, and rejects those outside of the repository.
4. **`rename`, `move`, `delete`, `undo` and `check --fix` change code.** Use them when the task asks for that, and instead of editing each place. New errors undo everything (`status: undone`). They list places in comments, strings and other files that they did not change.
5. **`unused` only suggests.** A framework, reflection or another project may use what it lists, above all what is `public`.

Exit codes: 0 complete, 1 error, failed tests or nothing changed, 2 invalid arguments, 3 incomplete.

## Options

`callwake <command> --help` lists all of them. Those of MCP that its schema leaves out:

- `file` can name a line, such as `src/cart.ts:12`, if a name occurs more than once.
- `context` and `outline` take several names or files, separated by commas. One call is cheaper than five.
- `impact`: `summary_only`, `limit`, `offset`, `path_filter`, `exclude`
- `rename`, `delete`: `dry_run`
- `review`: `base`, a commit to compare with, and `run`, to run the tests
- `check`: `hints`

## Good to know

- After an edit in Claude Code, a line that starts with `[callwake]` may already have the result. There is no need to check the file again unless it says `partial`, `stale` or `unavailable`. `[callwake] Not finished yet` lists errors that are left: fix them, or tell the user why not.
- A `[note: …]` below a clean result names what was not looked for, such as types in Ruby without Sorbet.
- Running tests, servers that run the build of a project (Java, Kotlin, Scala, C#, Swift, Zig, Elixir, Ruby) and those that come with it need the project in `trusted_workspaces`. That is the decision of the user: ask, and do not edit the configuration yourself.
- If a language server is missing, ask the user to run `callwake setup`.
- `callwake install --print-config json` prints the configuration for an MCP client.
