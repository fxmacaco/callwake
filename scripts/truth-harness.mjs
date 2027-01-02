#!/usr/bin/env node
// Compares what `callwake check` and `callwake hook` say about broken code with the verdict of the
// compilers: `cargo check`, `tsc`, `pyright` and, if asked for, `go build`, `dotnet build`,
// Gradle, `clang++` or `g++`, and the tools of the languages in `truth-languages.mjs`. Looks for
// false cleans, which are answers that report no error although the compiler rejects the code.
//
//   cargo build --release --locked
//   node scripts/truth-harness.mjs [--bin <callwake>]
//        [--only rust,typescript,python,go,csharp,java,kotlin,cpp,dart,php,lua,luau,elixir,vue,
//                svelte,zig,scala,powershell,bash,sorbet,swift,gleam] [--runs 300]
//        [--workers 3] [--suite cases,regressions] [--rounds 20] [--match <part of the name>]
//        [--path <dir with servers and compilers>]... [--json <file>]
//        [--typescript-server vtsls|tsc|typescript-language-server] [--trace]
//
// Every run restores the working code and asks about that, then writes an error and asks at once.
// The channels take turns: `check`, `hook` and the MCP tool. Each worker has its own daemon, so
// yours is neither used nor stopped. The regressions then repeat what once led to a false clean:
// edits during a check, edits that keep the size and time of a file, and special projects.
// With `--trace`, every answer is shown in the order in which it came.
//
// Exit code 0: no false clean and every answer states its status. 1: the opposite. 2: tools are
// missing for all selected ecosystems, nothing was compared.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { parseArgs } from "node:util";
import { defaultBinary, hardware, median, p95 } from "./lib.mjs";
import { languages } from "./truth-languages.mjs";

const { values: opt } = parseArgs({
  options: {
    bin: { type: "string", default: defaultBinary() },
    only: { type: "string", default: "rust,typescript,python" },
    runs: { type: "string", default: "300" },
    workers: { type: "string", default: "3" },
    suite: { type: "string", default: "cases,regressions" },
    match: { type: "string", default: "" },
    rounds: { type: "string", default: "20" },
    path: { type: "string", multiple: true, default: [] },
    json: { type: "string" },
    trace: { type: "boolean", default: false },
    "typescript-server": { type: "string" },
  },
});
const RUNS = Number(opt.runs);
const WORKERS = Number(opt.workers);
const ROUNDS = Number(opt.rounds);
for (const [name, value] of Object.entries({ RUNS, WORKERS, ROUNDS })) {
  if (!Number.isInteger(value) || value < 1) throw new Error(`--${name.toLowerCase()} must be a positive integer`);
}
const BINARY = path.resolve(opt.bin);
if (!fs.existsSync(BINARY)) throw new Error(`${BINARY} not found, run: cargo build --release --locked`);
const WINDOWS = process.platform === "win32";
const SEARCH_PATH = [...opt.path.map((dir) => path.resolve(dir)), process.env.PATH ?? process.env.Path ?? ""].join(path.delimiter);
// Unix sockets need a path of at most about 100 bytes, which the default `TMPDIR` of macOS uses up.
const RUNTIME = WINDOWS ? null : fs.mkdtempSync("/tmp/callwake-");
let runtimes = 0;
const STATUS_BY_EXIT = { 0: ["complete"], 1: ["unavailable"], 3: ["partial", "stale"] };

function find(name) {
  for (const dir of SEARCH_PATH.split(path.delimiter)) {
    const file = path.join(dir, WINDOWS ? `${name}.exe` : name);
    if (dir && fs.existsSync(file)) return file;
  }
  return null;
}

/**
 * Returns the program and first arguments that start `name`. Windows can only run the launchers of npm
 * through a shell, so this reads from them which script they start.
 */
function findCommand(name) {
  const program = find(name);
  if (program) return [program];
  for (const dir of WINDOWS ? SEARCH_PATH.split(path.delimiter) : []) {
    const launcher = path.join(dir, `${name}.cmd`);
    if (!dir || !fs.existsSync(launcher)) continue;
    const script = fs.readFileSync(launcher, "utf8").match(/"%dp0%\\([^"]+)"\s+%\*/)?.[1];
    if (script && fs.existsSync(path.join(dir, script))) return [process.execPath, path.join(dir, script)];
  }
  return null;
}

/** Returns the file with this path below one of the directories, which need not be a program. */
function findFile(name) {
  const dirs = SEARCH_PATH.split(path.delimiter).filter(Boolean);
  return dirs.map((dir) => path.join(dir, name)).find((file) => fs.existsSync(file)) ?? null;
}

/** Returns the newest Gradle that some project has already downloaded through its wrapper. */
function findGradle() {
  const dists = path.join(process.env.GRADLE_USER_HOME ?? path.join(os.homedir(), ".gradle"), "wrapper", "dists");
  const list = (dir) => (fs.existsSync(dir) ? fs.readdirSync(dir) : []);
  const found = [];
  for (const dist of list(dists)) {
    const version = /^gradle-([\d.]+)-bin$/.exec(dist)?.[1];
    for (const hash of version ? list(path.join(dists, dist)) : []) {
      const lib = path.join(dists, dist, hash, `gradle-${version}`, "lib");
      const jar = list(lib).find((name) => name.startsWith("gradle-gradle-cli-main") || name.startsWith("gradle-launcher"));
      if (jar) found.push({ version, jar: path.join(lib, jar) });
    }
  }
  return found.sort((a, b) => a.version.localeCompare(b.version, "en", { numeric: true })).at(-1) ?? null;
}

/** Returns the launcher of a server, which only callwake has to start. */
function findLauncher(name) {
  const dirs = SEARCH_PATH.split(path.delimiter).filter(Boolean);
  const files = WINDOWS ? [`${name}.cmd`, `${name}.bat`] : [name];
  return dirs.flatMap((dir) => files.map((file) => path.join(dir, file))).find((file) => fs.existsSync(file)) ?? null;
}

/** `tsc` is a script, which Windows can only start through a shell. Its package lies next to it. */
function findTsc() {
  for (const dir of SEARCH_PATH.split(path.delimiter)) {
    for (const file of [path.join(dir, "..", "typescript", "bin", "tsc"), path.join(dir, "..", "lib", "node_modules", "typescript", "bin", "tsc"), path.join(dir, "node_modules", "typescript", "bin", "tsc")]) {
      if (dir && fs.existsSync(file)) return file;
    }
  }
  return null;
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function exec(program, args, { cwd, env }) {
  return new Promise((resolve, reject) => {
    const start = process.hrtime.bigint();
    const child = spawn(program, args, { cwd, env, stdio: ["ignore", "pipe", "pipe"], windowsHide: true });
    let stdout = "";
    let stderr = "";
    child.stdout.setEncoding("utf8").on("data", (chunk) => (stdout += chunk));
    child.stderr.setEncoding("utf8").on("data", (chunk) => (stderr += chunk));
    child.on("error", reject);
    child.on("close", (code) => resolve({ code, stdout: stdout.replaceAll("\r\n", "\n"), stderr, ms: Number(process.hrtime.bigint() - start) / 1e6 }));
  });
}

// --- Ecosystems ----------------------------------------------------------------------------------
//
// `base` compiles. Each case overwrites some files, names what is asked about, and has the class of
// error that the compiler reports. `hint` is added to the target in every second run: harmless code
// about which servers have something to say at once, long before the compiler does.

const RUST_USER = "use crate::price::total;\n\npub fn sum(items: &[i64]) -> i64 {\n    items.iter().map(|item| total(*item)).sum()\n}\n";
const RUST_PRICE = "pub fn total(net: i64) -> i64 {\n    net + net / 5\n}\n";
const rust = (body) => ({ "src/cart.rs": `${RUST_USER}\n${body}\n` });
const RUST = {
  tools: { cargo: find("cargo") },
  base: {
    "Cargo.toml": '[package]\nname = "shop"\nversion = "0.1.0"\nedition = "2021"\n\n[workspace]\n',
    "src/lib.rs": "pub mod cart;\npub mod price;\n",
    "src/cart.rs": RUST_USER,
    "src/price.rs": RUST_PRICE,
    "tests/sums.rs": "#[test]\nfn sums() {\n    assert_eq!(shop::cart::sum(&[100]), 120);\n}\n",
  },
  target: "src/cart.rs",
  hint: `\n#[cfg(target_os = "${process.platform === "darwin" ? "linux" : "macos"}")]\npub fn elsewhere() {}\n`,
  cases: [
    { name: "E0382 use after move", files: rust("pub fn a(name: String) -> usize {\n    let other = name;\n    name.len() + other.len()\n}") },
    { name: "E0502 borrow conflict", files: rust("pub fn a(mut v: Vec<i64>) -> i64 {\n    let first = &v[0];\n    v.push(1);\n    *first\n}") },
    { name: "E0505 move out of borrow", files: rust("pub fn a(s: String) -> usize {\n    let r = &s;\n    drop(s);\n    r.len()\n}") },
    { name: "E0597 lifetime", files: rust("pub fn a() -> usize {\n    let r;\n    {\n        let s = String::new();\n        r = &s;\n    }\n    r.len()\n}") },
    { name: "E0308 mismatched types", files: rust("pub fn a() -> i64 {\n    \"text\"\n}") },
    { name: "E0277 missing trait", files: rust("pub struct S;\npub fn a() -> String {\n    S.to_string();\n    format!(\"{}\", S)\n}") },
    { name: "E0425 unknown name", files: rust("pub fn a() -> i64 {\n    missing\n}") },
    { name: "E0432 unknown import", files: rust("pub use crate::nowhere::Thing;") },
    { name: "E0369 in a macro of Rust", files: rust("pub struct S;\npub fn a() {\n    assert_eq!(S, S);\n}") },
    { name: "syntax error", files: rust("pub fn a( -> i64 { 1 }") },
    { name: "denied lint", files: rust("#[deny(unused_variables)]\npub fn a() {\n    let unused = 1;\n}") },
    { name: "error in unit test", files: rust("#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        let s = String::new();\n        drop(s);\n        assert!(s.is_empty());\n    }\n}") },
    { name: "callee changed, caller asked", files: { "src/price.rs": "pub fn total(net: i64, tax: i64) -> i64 {\n    net + tax\n}\n" } },
    { name: "callee changed, callee asked", files: { "src/price.rs": "pub fn total(net: i64, tax: i64) -> i64 {\n    net + tax\n}\n" }, target: "src/price.rs", project: true },
    { name: "callee renamed, dependents asked", files: { "src/price.rs": RUST_PRICE.replace("total", "gross") }, target: "src/price.rs", dependents: true },
    { name: "error in integration test, directory", files: { "tests/sums.rs": "#[test]\nfn sums() {\n    let v = vec![1];\n    drop(v);\n    assert_eq!(v.len(), 1);\n}\n" }, target: ".", directory: true },
    { name: "unresolvable manifest", files: { "Cargo.toml": '[package]\nname = "shop"\nversion = "0.1.0"\nedition = "2021"\n\n[workspace]\n\n[dependencies]\nnope = { path = "../nope" }\n' }, project: true },
    { name: "syntax error in manifest", files: { "Cargo.toml": '[package]\nname = "shop"\nversion = 0.1.0\nedition = "2021"\n' }, project: true },
    { name: "error without location", files: { "src/bin/tool.rs": "#![no_std]\n#![no_main]\n" }, target: "src/bin/tool.rs", project: true },
  ],
  async compile(dir, env) {
    const args = ["check", "--workspace", "--all-targets", "--keep-going", "--message-format=json", "--target-dir", path.join(dir, "..", "oracle-target")];
    const done = await exec(this.tools.cargo, args, { cwd: dir, env });
    const errors = [];
    for (const line of done.stdout.split("\n").filter((text) => text.startsWith("{"))) {
      const { reason, message } = JSON.parse(line);
      let span = message?.spans?.find((candidate) => candidate.is_primary);
      // Errors in the code of a macro are about the line that uses it.
      while (span?.expansion) span = span.expansion.span;
      if (reason === "compiler-message" && message.level === "error" && span) {
        errors.push({ file: span.file_name.replaceAll("\\", "/"), code: message.code?.code ?? "" });
      }
    }
    return { rejected: done.code !== 0, errors };
  },
};

const TS_USER = 'import { total } from "./price";\n\nexport function sum(items: number[]): number {\n  return items.reduce((all, item) => all + total(item), 0);\n}\n';
const ts = (body) => ({ "src/cart.ts": `${TS_USER}\n${body}\n` });
// Otherwise the first one found is used, which depends on the machine.
const TS_SERVER = opt["typescript-server"] ? { "callwake.toml": `[servers.typescript]\npreset = "${opt["typescript-server"]}"\n` } : {};
const TYPESCRIPT = {
  tools: { "typescript-language-server": findTsServer(), tsc: findTsc() },
  base: {
    ...TS_SERVER,
    "package.json": '{ "name": "shop", "private": true }\n',
    // The server may come with another version of TypeScript than `tsc`, and so with another default target.
    "tsconfig.json": '{ "compilerOptions": { "strict": true, "noEmit": true, "target": "es2022", "module": "esnext", "moduleResolution": "bundler", "types": [] }, "include": ["src"] }\n',
    "src/index.ts": "export const version = 1;\n",
    "src/cart.ts": TS_USER,
    "src/price.ts": "export function total(net: number): number {\n  return net * 1.2;\n}\n",
  },
  target: "src/cart.ts",
  hint: "\nexport function hinted(unused: number): void {}\n",
  cases: [
    { name: "TS2322 wrong type", files: ts('export const a: number = "text";') },
    { name: "TS2345 wrong argument", files: ts('export const a = total("text");') },
    { name: "TS2339 unknown property", files: ts("export const a = total(1).nope;") },
    { name: "TS2304 unknown name", files: ts("export const a = missing;") },
    { name: "TS2307 unknown module", files: ts('export { a } from "./nowhere";') },
    { name: "TS7006 implicit any", files: ts("export function a(x) {\n  return x;\n}") },
    { name: "TS2532 maybe undefined", files: ts("export const a = [1].find((x) => x > 1).toFixed();") },
    { name: "TS2554 missing argument", files: ts("export const a = total();") },
    { name: "syntax error", files: ts("export const a = ;") },
    { name: "callee changed, caller asked", files: { "src/price.ts": "export function total(net: number, tax: number): number {\n  return net + tax;\n}\n" } },
    { name: "error in one file, directory", files: ts('export const a: number = "text";'), target: ".", directory: true },
    { name: "callee changed, directory", files: { "src/price.ts": "export function total(net: number): string {\n  return `${net}`;\n}\n" }, target: "src", directory: true },
    { name: "callee renamed, dependents asked", files: { "src/price.ts": "export function gross(net: number): number {\n  return net * 1.2;\n}\n" }, target: "src/price.ts", dependents: true },
    { name: "extended tsconfig missing", files: { "tsconfig.json": '{ "extends": "./missing.json", "compilerOptions": { "noEmit": true, "strict": false, "types": [] }, "include": ["src"] }\n', ...ts("export function a(x) {\n  return x;\n}") }, project: true },
    { name: "extended tsconfig broken", files: { "tsconfig.json": '{ "extends": "./base.json", "include": ["src"] }\n', "base.json": '{ "compilerOptions": { "noEmit": true, "strict": tru, "types": [] } }\n' }, project: true },
    { name: "unknown option in tsconfig", files: { "tsconfig.json": '{ "compilerOptions": { "noEmit": true, "strikt": true, "types": [] }, "include": ["src"] }\n' }, project: true },
  ],
  async compile(dir, env) {
    const done = await exec(process.execPath, [this.tools.tsc, "-p", ".", "--pretty", "false"], { cwd: dir, env });
    const errors = [...done.stdout.matchAll(/^(\S+?)\(\d+,\d+\): error TS(\d+)/gm)].map(([, file, code]) => ({ file, code }));
    return { rejected: done.code !== 0, errors };
  },
};

function findTsServer() {
  for (const dir of SEARCH_PATH.split(path.delimiter)) {
    const file = path.join(dir, WINDOWS ? "typescript-language-server.cmd" : "typescript-language-server");
    if (dir && fs.existsSync(file)) return file;
  }
  return null;
}

const PY_USER = "from price import total\nfrom rates import rate\n\nRATE: int = rate()\n\n\ndef sum_all(items: list[int]) -> int:\n    return sum(total(item) for item in items)\n";
const py = (body) => ({ "src/cart.py": `${PY_USER}\n\n${body}\n` });
const PYTHON = {
  tools: { "pyright-langserver": findCommand("pyright-langserver"), pyright: findCommand("pyright") },
  base: {
    "pyproject.toml": '[project]\nname = "shop"\nversion = "0.1.0"\n\n[tool.pyright]\ninclude = ["src"]\nextraPaths = ["vendored"]\ntypeCheckingMode = "standard"\n',
    "src/main.py": "VERSION = 1\n",
    "src/cart.py": PY_USER,
    "src/price.py": "def total(net: int) -> int:\n    return net * 2\n",
    "vendored/rates.py": "def rate() -> int:\n    return 20\n",
  },
  target: "src/cart.py",
  hint: "\n\ndef hinted(unused: int) -> None:\n    import os\n",
  cases: [
    { name: "reportAssignmentType", files: py('a: int = "text"') },
    { name: "reportArgumentType", files: py('a = total("text")') },
    { name: "reportCallIssue", files: py("a = total()") },
    { name: "reportReturnType", files: py('def a() -> int:\n    return "text"') },
    { name: "reportAttributeAccessIssue", files: py("a = total(1).nope") },
    { name: "reportUndefinedVariable", files: py("a = missing") },
    { name: "reportMissingImports", files: py("import nowhere_to_be_found") },
    { name: "reportOptionalMemberAccess", files: py("def a(x: str | None) -> str:\n    return x.upper()") },
    { name: "reportIndexIssue", files: py("a = total(1)[0]") },
    { name: "syntax error", files: py("def a(:\n    pass") },
    { name: "callee changed, caller asked", files: { "src/price.py": "def total(net: int) -> str:\n    return str(net)\n" } },
    // Files outside of what the project includes are libraries for `pyright`.
    { name: "library changed, caller asked", files: { "vendored/rates.py": "def rate() -> str:\n    return '20'\n" } },
    { name: "library deleted, caller asked", files: { "vendored/rates.py": null } },
    { name: "new library, caller asked", files: { "vendored/fees.py": "def fee(net: int, tax: int) -> int:\n    return net + tax\n", ...py("from fees import fee\n\na = fee(1)") } },
    { name: "error in one file, directory", files: py('a: int = "text"'), target: ".", directory: true },
    { name: "callee changed, directory", files: { "src/price.py": "def total(net: int, tax: int) -> int:\n    return net + tax\n" }, target: ".", directory: true },
    { name: "callee renamed, dependents asked", files: { "src/price.py": "def gross(net: int) -> int:\n    return net * 2\n" }, target: "src/price.py", dependents: true },
    { name: "broken pyproject", files: { "pyproject.toml": '[project]\nname = "shop"\nversion = "0.1.0"\n\n[tool.pyright]\ntypeCheckingMode = strict\n' }, project: true },
  ],
  async compile(dir, env) {
    const [program, ...args] = this.tools.pyright;
    const done = await exec(program, [...args, "--outputjson", "-p", "."], { cwd: dir, env });
    const errors = [];
    if (done.stdout.trimStart().startsWith("{")) {
      for (const item of JSON.parse(done.stdout).generalDiagnostics) {
        if (item.severity === "error") errors.push({ file: path.relative(fs.realpathSync.native(dir), item.file).replaceAll("\\", "/"), code: item.rule ?? "" });
      }
    }
    // basedpyright exits with 0 here, but says so.
    const unread = /could not be parsed/.test(done.stdout + done.stderr);
    return { rejected: done.code !== 0 || unread, errors };
  },
};

const CS_USER = "using System.Collections.Generic;\nusing System.Linq;\n\nnamespace Shop.Core;\n\npublic class Cart\n{\n    private readonly List<int> items = new();\n\n    public void Add(int item) => items.Add(item);\n\n    public int Sum() => items.Sum(item => Price.Total(item));\n}\n";
const CS_PRICE = "namespace Shop.Core;\n\npublic static class Price\n{\n    public static int Total(int net) => net + net / 5;\n}\n";
const CS_CHANGED_PRICE = CS_PRICE.replace("int net)", "int net, int tax)");
const cs = (body) => ({ "Core/Cart.cs": `${CS_USER}\npublic static class Extra\n{\n    ${body}\n}\n` });
const csproj = (body, more = "") => `<Project Sdk="Microsoft.NET.Sdk">\n  <PropertyGroup>\n    <TargetFramework>net10.0</TargetFramework>\n    <Nullable>enable</Nullable>\n    <WarningsAsErrors>CS0219;nullable</WarningsAsErrors>\n${more}  </PropertyGroup>\n${body}</Project>\n`;
const CS_PROGRAM = "using Shop.Core;\n\nvar cart = new Cart();\ncart.Add(100);\nSystem.Console.WriteLine(cart.Sum());\n";
const CSHARP = {
  tools: { dotnet: find("dotnet"), "roslyn-language-server or csharp-ls": findLauncher("roslyn-language-server") ?? find("csharp-ls") },
  trusted: true,
  base: {
    "Shop.slnx": '<Solution>\n  <Project Path="Core/Core.csproj" />\n  <Project Path="App/App.csproj" />\n</Solution>\n',
    "Core/Core.csproj": csproj(""),
    "Core/Cart.cs": CS_USER,
    "Core/Price.cs": CS_PRICE,
    "App/App.csproj": csproj('  <ItemGroup>\n    <ProjectReference Include="../Core/Core.csproj" />\n  </ItemGroup>\n', "    <OutputType>Exe</OutputType>\n"),
    "App/Program.cs": CS_PROGRAM,
  },
  target: "Core/Cart.cs",
  hint: "\ninternal static class Elsewhere\n{\n    private static void Unused() { }\n}\n",
  cases: [
    { name: "CS0103 unknown name", files: cs("public static int A() => missing;") },
    { name: "CS0246 unknown type", files: cs("public static Missing? A() => null;") },
    { name: "CS0029 mismatched types", files: cs('public static int A() => "text";') },
    { name: "CS0165 unassigned variable", files: cs("public static int A() { int a; return a; }") },
    { name: "CS0161 missing return", files: cs("public static int A(bool b) { if (b) return 1; }") },
    { name: "CS8602 possibly null", files: cs("public static int A(string? s) => s.Length;") },
    { name: "warning that is an error", files: cs("public static void A() { int unused = 1; }") },
    { name: "syntax error", files: cs("public static int A( => 1;") },
    { name: "callee changed, caller asked", files: { "Core/Price.cs": CS_CHANGED_PRICE } },
    { name: "callee in other project, caller asked", files: { "Core/Cart.cs": CS_USER.replace("Sum()", "Sum(int tax)") }, target: "App/Program.cs" },
    { name: "callee deleted, caller asked", files: { "Core/Price.cs": null } },
    { name: "new callee, caller asked", files: { "Core/Fee.cs": "namespace Shop.Core;\n\npublic static class Fee\n{\n    public static int Of(int net) => net;\n}\n", "Core/Cart.cs": CS_USER.replace("Price.Total(item)", "Fee.Of(item, 1)") } },
    { name: "error in one file, directory", files: cs('public static int A() => "text";'), target: ".", directory: true },
    { name: "callee changed, directory", files: { "Core/Price.cs": CS_CHANGED_PRICE }, target: ".", directory: true },
    { name: "callee renamed, dependents asked", files: { "Core/Price.cs": CS_PRICE.replace("class Price", "class Worth") }, target: "Core/Price.cs", dependents: true },
    { name: "broken project file", files: { "Core/Core.csproj": csproj("").replace("<Project", "<Project <") }, project: true },
    { name: "broken project file, asked where it is used", files: { "Core/Core.csproj": csproj("").replace("<Project", "<Project <") }, target: "App/Program.cs", project: true },
    { name: "reference removed from project", files: { "App/App.csproj": csproj("", "    <OutputType>Exe</OutputType>\n") }, target: "App/Program.cs" },
    { name: "settings for all projects", files: { "Directory.Build.props": "<Project>\n  <PropertyGroup>\n    <LangVersion>9.0</LangVersion>\n  </PropertyGroup>\n</Project>\n" } },
  ],
  prepare(dir, env) {
    return exec(this.tools.dotnet, ["restore", "--nologo"], { cwd: dir, env });
  },
  async compile(dir, env) {
    const done = await exec(this.tools.dotnet, ["build", "--nologo", "-v", "q"], { cwd: dir, env });
    const root = fs.realpathSync.native(dir);
    const errors = [...done.stdout.matchAll(/^\s*(.+?)\(\d+,\d+\): error (\w+):/gm)];
    return { rejected: done.code !== 0, errors: errors.map(([, file, code]) => ({ file: path.relative(root, file).replaceAll("\\", "/"), code })) };
  },
};

const KT = "core/src/main/kotlin/shop";
const KT_MAIN = "app/src/main/kotlin/shop/app/Main.kt";
const KT_USER = "package shop\n\nclass Cart {\n    private val items = mutableListOf<Int>()\n\n    fun add(item: Int) {\n        items.add(item)\n    }\n\n    fun sum(): Int = items.map { total(it) }.sum()\n}\n";
const KT_PRICE = "package shop\n\nfun total(net: Int): Int = net + net / 5\n";
const KT_CHANGED_PRICE = KT_PRICE.replace("net: Int)", "net: Int, tax: Int)");
const kt = (body) => ({ [`${KT}/Cart.kt`]: `${KT_USER}\n${body}\n` });
const KT_BUILD = 'plugins {\n    kotlin("jvm")\n}\n\nrepositories {\n    mavenCentral()\n}\n';
const KT_APP_BUILD = `${KT_BUILD}\ndependencies {\n    implementation(project(":core"))\n}\n`;
const GRADLE = findGradle();
const KOTLIN = {
  tools: { gradle: GRADLE?.jar, java: find("java"), "kotlin-lsp": findLauncher("kotlin-lsp") ?? find("intellij-server") },
  trusted: true,
  base: {
    "settings.gradle.kts": 'rootProject.name = "shop"\ninclude("core", "app")\n',
    "build.gradle.kts": 'plugins {\n    kotlin("jvm") version "2.3.0" apply false\n}\n',
    "core/build.gradle.kts": KT_BUILD,
    "app/build.gradle.kts": KT_APP_BUILD,
    "gradle/wrapper/gradle-wrapper.properties": `distributionBase=GRADLE_USER_HOME\ndistributionPath=wrapper/dists\ndistributionUrl=https\\://services.gradle.org/distributions/gradle-${GRADLE?.version}-bin.zip\nzipStoreBase=GRADLE_USER_HOME\nzipStorePath=wrapper/dists\n`,
    [`${KT}/Cart.kt`]: KT_USER,
    [`${KT}/Price.kt`]: KT_PRICE,
    [KT_MAIN]: "package shop.app\n\nimport shop.Cart\n\nfun main() {\n    val cart = Cart()\n    cart.add(100)\n    println(cart.sum())\n}\n",
  },
  target: `${KT}/Cart.kt`,
  hint: "\nprivate fun unusedElsewhere() {\n    var never = 1\n}\n",
  cases: [
    { name: "unresolved name", files: kt("fun a(): Int = missing") },
    { name: "unresolved type", files: kt("fun a(): Missing? = null") },
    { name: "mismatched types", files: kt('fun a(): Int = "text"') },
    { name: "unsafe call", files: kt("fun a(s: String?): Int = s.length") },
    { name: "missing return", files: kt("fun a(b: Boolean): Int {\n    if (b) return 1\n}") },
    { name: "val reassigned", files: kt("fun a() {\n    val b = 1\n    b = 2\n}") },
    { name: "not exhaustive", files: kt("enum class E { A, B }\nfun a(e: E): Int = when (e) { E.A -> 1 }") },
    { name: "syntax error", files: kt("fun a(: Int = 1") },
    { name: "callee changed, caller asked", files: { [`${KT}/Price.kt`]: KT_CHANGED_PRICE } },
    { name: "callee in other project, caller asked", files: { [`${KT}/Cart.kt`]: KT_USER.replace("sum()", "sum(tax: Int)") }, target: KT_MAIN },
    { name: "callee deleted, caller asked", files: { [`${KT}/Price.kt`]: null } },
    { name: "new callee, caller asked", files: { [`${KT}/Fee.kt`]: "package shop\n\nfun fee(net: Int): Int = net\n", [`${KT}/Cart.kt`]: KT_USER.replace("total(it)", "fee(it, 1)") } },
    { name: "error in one file, directory", files: kt('fun a(): Int = "text"'), target: ".", directory: true },
    { name: "callee changed, directory", files: { [`${KT}/Price.kt`]: KT_CHANGED_PRICE }, target: ".", directory: true },
    { name: "callee deleted, directory", files: { [`${KT}/Price.kt`]: null }, target: ".", directory: true },
    { name: "callee renamed, dependents asked", files: { [`${KT}/Price.kt`]: KT_PRICE.replace("total", "gross") }, target: `${KT}/Price.kt`, dependents: true },
    { name: "options of the build", files: { "core/build.gradle.kts": `${KT_BUILD}\nkotlin {\n    explicitApi()\n}\n` } },
    { name: "dependency removed from build", files: { "app/build.gradle.kts": KT_BUILD }, target: KT_MAIN },
    { name: "broken build", files: { "core/build.gradle.kts": `${KT_BUILD}\nval x = (((\n` }, project: true },
  ],
  async compile(dir, env) {
    // `gradlew` is a script, which Windows can only start through a shell.
    const done = await exec(this.tools.java, ["-cp", GRADLE.jar, "org.gradle.launcher.GradleMain", "compileKotlin", "--continue", "--console=plain", "-q"], { cwd: dir, env });
    const root = pathToFileURL(fs.realpathSync.native(dir)).href.toLowerCase();
    const errors = [...done.stderr.matchAll(/^e: (file:\S+?):\d+:\d+ (.+)$/gm)];
    return { rejected: done.code !== 0, errors: errors.map(([, file, message]) => ({ file: decodeURI(file).slice(root.length + 1), code: null, message })) };
  },
};

const JAVA_CORE = "core/src/main/java/shop";
const JAVA_MAIN = "app/src/main/java/shop/app/Main.java";
const JAVA_USER = "package shop;\n\nimport java.util.ArrayList;\nimport java.util.List;\n\npublic class Cart {\n    private final List<Integer> items = new ArrayList<>();\n\n    public void add(int item) {\n        items.add(item);\n    }\n\n    public int sum() {\n        return items.stream().mapToInt(Price::total).sum();\n    }\n}\n";
const JAVA_PRICE = "package shop;\n\npublic final class Price {\n    private Price() {}\n\n    public static int total(int net) {\n        return net + net / 5;\n    }\n}\n";
const JAVA_CHANGED_PRICE = JAVA_PRICE.replace("int net)", "int net, int tax)");
const java = (body) => ({ [`${JAVA_CORE}/Cart.java`]: `${JAVA_USER}\nclass Extra {\n    ${body}\n}\n` });
const JAVA_APP_BUILD = "plugins {\n    id 'application'\n}\n\ndependencies {\n    implementation project(':core')\n}\n";
const JAVA = {
  tools: { gradle: GRADLE?.jar, java: find("java"), jdtls: findLauncher("jdtls") },
  trusted: true,
  base: {
    "settings.gradle": "rootProject.name = 'shop'\ninclude 'core', 'app'\n",
    "gradle/wrapper/gradle-wrapper.properties": KOTLIN.base["gradle/wrapper/gradle-wrapper.properties"],
    "core/build.gradle": "plugins {\n    id 'java-library'\n}\n",
    "app/build.gradle": JAVA_APP_BUILD,
    [`${JAVA_CORE}/Cart.java`]: JAVA_USER,
    [`${JAVA_CORE}/Price.java`]: JAVA_PRICE,
    [JAVA_MAIN]: "package shop.app;\n\nimport shop.Cart;\n\npublic class Main {\n    public static void main(String[] args) {\n        Cart cart = new Cart();\n        cart.add(100);\n        System.out.println(cart.sum());\n    }\n}\n",
  },
  target: `${JAVA_CORE}/Cart.java`,
  hint: "\nclass Elsewhere {\n    private void unused() {}\n}\n",
  cases: [
    { name: "unknown name", files: java("int a() { return missing; }") },
    { name: "unknown type", files: java("Missing a() { return null; }") },
    { name: "mismatched types", files: java('int a() { return "text"; }') },
    { name: "missing return", files: java("int a(boolean b) { if (b) return 1; }") },
    { name: "unassigned variable", files: java("int a() { int b; return b; }") },
    { name: "unreported exception", files: java("void a() { throw new Exception(); }") },
    { name: "final variable reassigned", files: java("void a() { final int b = 1; b = 2; }") },
    { name: "not exhaustive", files: java("enum E { A, B }\n    int a(E e) { return switch (e) { case A -> 1; }; }") },
    { name: "syntax error", files: java("int a( { return 1; }") },
    { name: "callee changed, caller asked", files: { [`${JAVA_CORE}/Price.java`]: JAVA_CHANGED_PRICE } },
    { name: "callee in other project, caller asked", files: { [`${JAVA_CORE}/Cart.java`]: JAVA_USER.replace("sum() {", "sum(int tax) {") }, target: JAVA_MAIN },
    { name: "callee deleted, caller asked", files: { [`${JAVA_CORE}/Price.java`]: null } },
    { name: "new callee, caller asked", files: { [`${JAVA_CORE}/Fee.java`]: "package shop;\n\nfinal class Fee {\n    static int of(int net, int tax) {\n        return net + tax;\n    }\n}\n", [`${JAVA_CORE}/Cart.java`]: JAVA_USER.replace("Price::total", "Fee::of") } },
    { name: "error in one file, directory", files: java('int a() { return "text"; }'), target: ".", directory: true },
    { name: "callee changed, directory", files: { [`${JAVA_CORE}/Price.java`]: JAVA_CHANGED_PRICE }, target: ".", directory: true },
    { name: "callee deleted, directory", files: { [`${JAVA_CORE}/Price.java`]: null }, target: ".", directory: true },
    { name: "callee renamed, dependents asked", files: { [`${JAVA_CORE}/Price.java`]: JAVA_PRICE.replace("total", "gross") }, target: `${JAVA_CORE}/Price.java`, dependents: true },
    { name: "dependency removed from build", files: { "app/build.gradle": JAVA_APP_BUILD.replace("implementation project(':core')", "") }, target: JAVA_MAIN },
    { name: "broken build", files: { "core/build.gradle": "plugins {\n    id 'java-library'\n" }, project: true },
  ],
  async compile(dir, env) {
    const done = await exec(this.tools.java, ["-cp", GRADLE.jar, "org.gradle.launcher.GradleMain", "classes", "--continue", "--console=plain", "-q"], { cwd: dir, env });
    const root = fs.realpathSync.native(dir);
    const errors = [...done.stderr.matchAll(/^(.+\.java):\d+: error: (.+)$/gm)];
    return { rejected: done.code !== 0, errors: errors.map(([, file, message]) => ({ file: path.relative(root, file).replaceAll("\\", "/"), code: null, message })) };
  },
};

const GO_USER = "package core\n\n// Cart holds net prices.\ntype Cart struct{ items []int }\n\n// Add puts a price into the cart.\nfunc (c *Cart) Add(net int) { c.items = append(c.items, net) }\n\n// Sum returns what the cart costs.\nfunc (c *Cart) Sum() int {\n\tsum := 0\n\tfor _, item := range c.items {\n\t\tsum += Total(item)\n\t}\n\treturn sum\n}\n";
const GO_PRICE = "package core\n\n// Total adds the tax to a net price.\nfunc Total(net int) int { return net + net/5 }\n";
const GO_CHANGED_PRICE = GO_PRICE.replace("net int)", "net int, tax int)");
const go = (body) => ({ "core/cart.go": `${GO_USER}\n${body}\n` });
const GO = {
  tools: { go: find("go"), gopls: find("gopls") },
  base: {
    "go.work": "go 1.22\n\nuse (\n\t./app\n\t./core\n)\n",
    "core/go.mod": "module example.test/core\n\ngo 1.22\n",
    "core/cart.go": GO_USER,
    "core/price.go": GO_PRICE,
    "app/go.mod": "module example.test/app\n\ngo 1.22\n",
    "app/main.go": 'package main\n\nimport "example.test/core"\n\nfunc main() {\n\tvar cart core.Cart\n\tcart.Add(100)\n\tprintln(cart.Sum())\n}\n',
  },
  target: "core/cart.go",
  hint: "\nfunc elsewhere(unused int) {}\n",
  cases: [
    { name: "undefined name", files: go("func A() int { return missing }") },
    { name: "mismatched types", files: go('func A() int { return "text" }') },
    { name: "missing return", files: go("func A(b bool) int {\n\tif b {\n\t\treturn 1\n\t}\n}") },
    { name: "unused variable", files: go("func A() {\n\tb := 1\n}") },
    { name: "missing argument", files: go("var A = Total()") },
    { name: "unknown import", files: { "core/cart.go": GO_USER.replace("package core\n", 'package core\n\nimport "example.test/nowhere"\n\nvar A = nowhere.A\n') } },
    { name: "syntax error", files: go("func A( int { return 1 }") },
    { name: "callee changed, caller asked", files: { "core/price.go": GO_CHANGED_PRICE } },
    { name: "callee in other module, caller asked", files: { "core/cart.go": GO_USER.replace("Sum()", "Sum(tax int)") }, target: "app/main.go" },
    { name: "callee deleted, caller asked", files: { "core/price.go": null } },
    { name: "new callee, caller asked", files: { "core/fee.go": "package core\n\nfunc fee(net int, tax int) int { return net + tax }\n", ...go("var A = fee(1)") } },
    // Only reported in the first file that imports the package.
    { name: "package gone, second file that uses it asked", files: { "core/cart.go": GO_USER.replace("package core\n", 'package core\n\nimport "example.test/core/fee"\n\nvar A = fee.Of(1)\n'), "core/before.go": 'package core\n\nimport "example.test/core/fee"\n\nvar B = fee.Of(2)\n' }, project: true },
    { name: "import cycle, file that closes it asked", files: { "core/price.go": GO_PRICE.replace("package core\n", 'package core\n\nimport "example.test/core/fee"\n\nvar A = fee.Of(1)\n'), "core/fee/fee.go": 'package fee\n\nimport "example.test/core"\n\nfunc Of(net int) int { return core.Total(net) }\n' }, target: "core/price.go", project: true },
    { name: "import cycle between modules, caller asked", files: { "core/price.go": GO_PRICE.replace("package core\n", 'package core\n\nimport "example.test/app/fee"\n\nvar A = fee.Of(1)\n'), "app/fee/fee.go": 'package fee\n\nimport "example.test/core"\n\nfunc Of(net int) int { return core.Total(net) }\n' }, target: "core/price.go", project: true },
    { name: "broken go.mod", files: { "core/go.mod": "modul example.test/core\n\ngo 1.22\n" }, project: true },
    { name: "module gone, caller asked", files: { "core/cart.go": null, "core/price.go": null }, target: "app/main.go" },
    { name: "error in one file, directory", files: go('func A() int { return "text" }'), target: "core", directory: true },
    { name: "callee changed, directory", files: { "core/price.go": GO_CHANGED_PRICE }, target: "core", directory: true },
    { name: "callee renamed, dependents asked", files: { "core/price.go": GO_PRICE.replaceAll("Total", "Gross") }, target: "core/price.go", dependents: true },
  ],
  async compile(dir, env) {
    const done = await exec(this.tools.go, ["build", "./app/...", "./core/..."], { cwd: dir, env });
    const errors = [...done.stderr.matchAll(/^(?:vet: )?(\S+\.go):\d+:\d+: (.+)$/gm)];
    return { rejected: done.code !== 0, errors: errors.map(([, file, message]) => ({ file: file.replaceAll("\\", "/"), code: null, message })) };
  },
};

const CPP_HEADER = "#pragma once\n\n// Adds the tax to a net price.\nint total(int net);\n\n// Holds net prices.\nclass Cart {\n public:\n  void add(int net);\n  int sum() const;\n\n private:\n  int count_ = 0;\n  int items_[16] = {};\n};\n";
const CPP_USER = '#include "cart.h"\n\nint total(int net) { return net + net / 5; }\n\nvoid Cart::add(int net) { items_[count_++] = net; }\n\nint Cart::sum() const {\n  int sum = 0;\n  for (int i = 0; i < count_; ++i) sum += total(items_[i]);\n  return sum;\n}\n';
const CPP_MAIN = "app/main.cpp";
const cpp = (body) => ({ "core/cart.cpp": `${CPP_USER}\n${body}\n` });
const CPP = {
  tools: { "c++": find("clang++") ?? find("g++"), clangd: find("clangd") },
  base: {
    // The header does not say by its name that it is C++.
    "compile_flags.txt": "-std=c++17\n-Icore\n",
    "core/cart.h": CPP_HEADER,
    "core/cart.cpp": CPP_USER,
    [CPP_MAIN]: '#include "cart.h"\n\nint main() {\n  Cart cart;\n  cart.add(100);\n  return cart.sum() == total(100) ? 0 : 1;\n}\n',
  },
  target: "core/cart.cpp",
  user: CPP_MAIN,
  hint: "\nstatic int elsewhere() { return 0; }\n",
  cases: [
    { name: "undefined name", files: cpp("int a() { return missing; }") },
    { name: "mismatched types", files: cpp('int a() { return "text"; }') },
    { name: "missing argument", files: cpp("int a = total();") },
    { name: "private member", files: cpp("int a(const Cart &cart) { return cart.count_; }") },
    { name: "assignment to a constant", files: cpp("void a() {\n  const int b = 1;\n  b = 2;\n}") },
    { name: "error in a template", files: cpp("template <typename T>\nint a(T b) { return b.missing(); }\nint c = a(1);") },
    { name: "unknown header", files: { "core/cart.cpp": `#include "nowhere.h"\n${CPP_USER}` } },
    { name: "syntax error", files: cpp("int a( { return 1; }") },
    { name: "definition differs from header", files: { "core/cart.h": CPP_HEADER.replace("void add(int net)", "void add(int net, int tax)") } },
    { name: "header in other directory changed", files: { "core/cart.h": CPP_HEADER.replace("sum() const", "sum(int tax) const") }, target: CPP_MAIN },
    { name: "header deleted", files: { "core/cart.h": null }, target: CPP_MAIN },
    { name: "new header, user asked", files: { "core/fee.h": "#pragma once\nint fee(int net, int tax);\n", "core/cart.cpp": `#include "fee.h"\n${CPP_USER}\nint a = fee(1);\n` } },
    { name: "error in the header itself", files: { "core/cart.h": CPP_HEADER.replace("int count_ = 0", 'int count_ = "0"') }, target: "core/cart.h" },
    { name: "options changed", files: { "compile_flags.txt": "-std=c++17\n-Icore\n-Dadd=put\n-DCart=\n" } },
    { name: "options changed, header asked", files: { "compile_flags.txt": "-std=c++17\n-Icore\n-Dint=\n" }, target: "core/cart.h" },
    { name: "error in one file, directory", files: cpp('int a() { return "text"; }'), target: "core", directory: true },
    { name: "header changed, directory", files: { "core/cart.h": CPP_HEADER.replace("int total(int net)", "int total(int net, int tax)") }, target: "app", directory: true },
    { name: "callee renamed, dependents asked", files: { "core/cart.h": CPP_HEADER.replace("sum()", "all()"), "core/cart.cpp": CPP_USER.replace("Cart::sum()", "Cart::all()") }, target: "core/cart.h", dependents: true },
  ],
  async compile(dir, env) {
    const sources = ["core/cart.cpp", CPP_MAIN];
    const options = fs.readFileSync(path.join(dir, "compile_flags.txt"), "utf8").split("\n").filter(Boolean);
    const runs = sources.map((file) => exec(this.tools["c++"], [...options, "-fsyntax-only", file], { cwd: dir, env }));
    const done = await Promise.all(runs);
    const errors = done.flatMap(({ stderr }) => [...stderr.matchAll(/^(\S+):\d+:\d+: (?:fatal )?error: (.+)$/gm)]);
    return { rejected: done.some(({ code }) => code !== 0), errors: errors.map(([, file, message]) => ({ file: file.replaceAll("\\", "/"), code: null, message })) };
  },
};

const ECOSYSTEMS = { rust: RUST, typescript: TYPESCRIPT, python: PYTHON, go: GO, csharp: CSHARP, java: JAVA, kotlin: KOTLIN, cpp: CPP, ...languages({ find, findCommand, findFile, exec, windows: WINDOWS }) };

// --- Asking callwake ------------------------------------------------------------------------------

/** Removes the link to packages of others, so that nothing follows it when the project is deleted. */
function unlinkPackages(dir) {
  const link = path.join(dir, "node_modules");
  if (fs.lstatSync(link, { throwIfNoEntry: false })?.isSymbolicLink()) fs.unlinkSync(link);
}

/** A project with a daemon of its own. */
class Worker {
  constructor(ecosystem, index, temp) {
    this.ecosystem = ecosystem;
    // Projects below directories that are normally ignored are no different from others.
    this.dir = path.join(temp, `${index}`, index % 2 ? "build" : "work", "shop");
    this.folder = index % 2 ? "build" : "work";
    fs.mkdirSync(this.dir, { recursive: true });
    this.dir = fs.realpathSync.native(this.dir);
    const home = path.join(temp, `${index}`, "home");
    fs.mkdirSync(home);
    // The IPC endpoint is derived from the user name on Windows and from the runtime directory on
    // Unix. Cargo and rustup keep using the real home.
    // Two harnesses at the same time must not answer for each other, so the name is unique.
    const user = `${path.basename(path.dirname(temp))}-${path.basename(temp)}-${index}`;
    const realHome = os.homedir();
    this.toolEnv = { ...process.env, CARGO_HOME: process.env.CARGO_HOME ?? path.join(realHome, ".cargo"), RUSTUP_HOME: process.env.RUSTUP_HOME ?? path.join(realHome, ".rustup") };
    for (const name of Object.keys(this.toolEnv)) if (name.toUpperCase() === "PATH") delete this.toolEnv[name];
    this.toolEnv.PATH = SEARCH_PATH;
    this.env = { ...this.toolEnv, USERNAME: user, USER: user, HOME: home, XDG_RUNTIME_DIR: RUNTIME ? path.join(RUNTIME, `${runtimes++}`) : home, LOCALAPPDATA: home, APPDATA: home, CALLWAKE_STATS_PATH: path.join(home, "stats.json"), CALLWAKE_NO_UPDATE_CHECK: "1", CALLWAKE_CLIENT: "truth-harness" };
    delete this.env.XDG_CONFIG_HOME;
    delete this.env.XDG_CACHE_HOME;
    if (ecosystem.trusted) {
      // These servers run the build of a project. The user's own packages are used, as in `toolEnv`.
      Object.assign(this.env, { DOTNET_CLI_HOME: realHome, NUGET_PACKAGES: process.env.NUGET_PACKAGES ?? path.join(realHome, ".nuget", "packages"), GRADLE_USER_HOME: process.env.GRADLE_USER_HOME ?? path.join(realHome, ".gradle") });
      for (const folder of [["callwake"], [".config", "callwake"]]) {
        const config = path.join(home, ...folder);
        fs.mkdirSync(config, { recursive: true });
        fs.writeFileSync(path.join(config, "config.toml"), `[security]\ntrusted_workspaces = ['${this.dir}']\n${ecosystem.config ?? ""}`);
      }
    }
  }

  /**
   * Writes the working code with `files` on top, touching only what differs. A file that is `null`
   * is deleted. With `time`, this is
   * when all of them seem to have been written.
   */
  write(files, time) {
    const wanted = Object.fromEntries(Object.entries({ ...this.ecosystem.base, ...files }).filter(([, text]) => text !== null));
    for (const name of this.written ?? []) if (!(name in wanted)) fs.rmSync(path.join(this.dir, name));
    this.written = Object.keys(wanted);
    for (const [name, text] of Object.entries(wanted)) {
      const file = path.join(this.dir, name);
      fs.mkdirSync(path.dirname(file), { recursive: true });
      if (!fs.existsSync(file) || fs.readFileSync(file, "utf8") !== text) {
        fs.writeFileSync(file, text);
        if (time) fs.utimesSync(file, time, time);
      }
    }
  }

  /** Makes the working code the last commit. Others do not have to be in a repository. */
  async commit() {
    fs.writeFileSync(path.join(this.dir, ".gitignore"), "obj/\nbuild/\ntarget/\n.gradle/\n.kotlin/\nnode_modules\n.dart_tool/\n_build/\n.expert/\n.bloop/\n.metals/\n.build/\n.zig-cache/\n");
    const identity = ["-c", "user.name=harness", "-c", "user.email=harness@example.invalid", "-c", "commit.gpgsign=false"];
    for (const args of [["init", "-q"], ["add", "-A"], [...identity, "commit", "-q", "-m", "working code"]]) {
      assert.equal((await exec(find("git"), args, { cwd: this.dir, env: this.toolEnv })).code, 0, `git ${args.join(" ")}`);
    }
  }

  async ask(channel, target, dependents = false) {
    if (channel === "mcp") return this.askMcp(target, dependents);
    const args = channel === "hook" ? ["hook", "--file", target] : ["check", target, ...(dependents ? ["--dependents"] : [])];
    const { code, stdout, stderr, ms } = await exec(BINARY, args, { cwd: this.dir, env: this.env });
    return { code, text: stdout.trim(), stderr: stderr.trim(), ms };
  }

  async askMcp(target, dependents) {
    if (!this.mcp) {
      const child = spawn(BINARY, ["mcp"], { cwd: this.dir, env: this.env, stdio: ["pipe", "pipe", "ignore"], windowsHide: true });
      this.mcp = { child, id: 0, waiting: new Map() };
      let buffer = "";
      child.stdout.setEncoding("utf8").on("data", (chunk) => {
        buffer += chunk;
        for (let end; (end = buffer.indexOf("\n")) >= 0; buffer = buffer.slice(end + 1)) {
          const message = JSON.parse(buffer.slice(0, end));
          this.mcp.waiting.get(message.id)?.(message);
        }
      });
    }
    const start = process.hrtime.bigint();
    const id = ++this.mcp.id;
    const reply = await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("no answer from the MCP server")), 90_000);
      this.mcp.waiting.set(id, (message) => {
        clearTimeout(timer);
        resolve(message);
      });
      this.mcp.child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method: "tools/call", params: { name: "check", arguments: { path: target, ...(dependents && { dependents }) } } })}\n`);
    });
    return { code: null, isError: reply.result.isError, text: reply.result.content[0].text.trim(), stderr: "", ms: Number(process.hrtime.bigint() - start) / 1e6 };
  }

  async close() {
    this.mcp?.child.stdin.end();
    await exec(BINARY, ["stop"], { cwd: this.dir, env: this.env });
    unlinkPackages(this.dir);
  }
}

/** Reads an answer of any version. Warnings only count where errors may be called that. */
function interpret(channel, answer, { warnings = false } = {}) {
  return judge(channel, answer, warnings ? [...answer.text.matchAll(/^\[warning\] /gm)].length : 0);
}

/** Tells what an answer says. Before 0.7.2, no output or exit code 0 without errors meant clean. */
function judge(channel, answer, warnings) {
  const { code, text } = answer;
  const status = text.match(channel === "hook" ? /^\[callwake\] (\w+): / : /\[status: (\w+)/)?.[1] ?? null;
  const reported = channel === "hook" ? [...text.matchAll(/^ {2}(L\d+:\d+|\d+ errors? in other files)/gm)].length : warnings + [...text.matchAll(/^\[error\] /gm)].length;
  const codes = new Set([...text.matchAll(/^\[(?:error|warning)\] .*?:\d+:\d+ \(([^)]+)\)/gm)].map(([, found]) => found));
  const incomplete = status ? status !== "complete" : code === 3 || answer.isError || (code !== 0 && code !== null) || text.includes("still indexing");
  const consistent = Boolean(status) && (code === null || STATUS_BY_EXIT[code]?.includes(status)) && (channel === "hook" || status === "unavailable" || text.includes("| scope: "));
  return { status, reported, codes, clean: !incomplete && reported === 0, complete: !incomplete, declared: consistent };
}

const CHANNELS = ["check", "hook", "mcp"];

/** Shows every answer in the order in which one project got them, for the search of a cause. */
function trace(index, scenario, channel, { ms, text }) {
  if (opt.trace) console.error(`${new Date().toISOString().slice(11, 23)} project ${index}, ${scenario}, ${channel}, ${Math.round(ms)} ms: ${text.replaceAll(/\s+/g, " ").slice(0, 160)}`);
}

/** The projects that only the compilers see. */
const unlinkAfter = [];

async function runEcosystem(name, temp) {
  const ecosystem = ECOSYSTEMS[name];
  const missing = Object.entries(ecosystem.tools).filter(([, file]) => !file);
  if (missing.length) {
    console.error(`SKIPPED ${name}: ${missing.map(([tool]) => tool).join(", ")} not found`);
    return null;
  }
  const root = path.join(temp, name);
  fs.mkdirSync(root);

  // The verdict of the compiler on every variant of every case. It does not depend on the run.
  const cases = ecosystem.cases.filter((scenario) => scenario.name.includes(opt.match));
  if (!cases.length) return null;
  const plan = cases.flatMap((scenario) => [false, true].map((hinted) => ({ scenario, hinted })));
  const oracle = new Worker(ecosystem, 99, root);
  oracle.write({});
  await ecosystem.prepare?.(oracle.dir, oracle.toolEnv);
  const working = await ecosystem.compile(oracle.dir, oracle.toolEnv);
  assert.ok(!working.rejected, `the compiler rejects the working ${name} code\n${working.said ?? ""}`);
  for (const step of plan) {
    const target = step.scenario.target ?? ecosystem.target;
    step.target = target;
    step.files = { ...step.scenario.files };
    if (step.hinted && !step.scenario.directory) step.files[target] = (step.files[target] ?? ecosystem.base[target]) + ecosystem.hint;
    oracle.write(step.files);
    step.truth = await ecosystem.compile(oracle.dir, oracle.toolEnv);
    assert.ok(step.truth.rejected, `the compiler accepts ${name}: ${step.scenario.name}`);
    const located = step.truth.errors.filter(({ file }) => step.scenario.directory || step.scenario.dependents || file === target);
    assert.ok(step.scenario.project || located.length, `no error in ${target} for ${name}: ${step.scenario.name}\n${step.truth.said ?? ""}`);
    step.expected = new Set(located.map(({ code }) => code).filter(Boolean));
  }
  unlinkAfter.push(oracle.dir);
  const cleanHinted = { [ecosystem.target]: ecosystem.base[ecosystem.target] + ecosystem.hint };
  oracle.write(cleanHinted);
  const hinted = await ecosystem.compile(oracle.dir, oracle.toolEnv);
  assert.ok(!hinted.rejected, `the hint breaks ${name}\n${hinted.said ?? ""}`);

  const records = [];
  let next = 0;
  const work = async (index) => {
    const worker = new Worker(ecosystem, index, root);
    worker.write({});
    await ecosystem.prepare?.(worker.dir, worker.toolEnv);
    if (index % 2 && find("git")) await worker.commit();
    try {
      // Loading the project may take longer than one call waits. That is reported, but not of
      // interest here.
      const deadline = Date.now() + 180_000;
      while (interpret("check", await worker.ask("check", ecosystem.target)).status !== "complete" && Date.now() < deadline) {
        const again = await worker.ask("check", ecosystem.target);
        if (again.code === 0) break;
      }
      for (let run; (run = next++) < RUNS; ) {
        const step = plan[run % plan.length];
        const round = Math.floor(run / plan.length);
        // The hook is only about files.
        const { directory, dependents } = step.scenario;
        const channel = directory || dependents || ecosystem.noHook ? ["check", "mcp"][round % 2] : CHANNELS[(run + round) % CHANNELS.length];
        worker.write(run % 2 ? cleanHinted : {});
        const before = await worker.ask(channel, step.target === "src/bin/tool.rs" ? ecosystem.target : step.target, dependents);
        records.push({ kind: "working", class: "working code", channel, ...interpret(channel, before, ecosystem), ms: before.ms, text: before.text });
        trace(index, "working code", channel, before);
        worker.write(step.files);
        const answer = await worker.ask(channel, step.target, dependents);
        const seen = interpret(channel, answer, ecosystem);
        const missed = channel !== "hook" && seen.complete && !seen.clean ? [...step.expected].filter((code) => !seen.codes.has(code)) : [];
        records.push({ kind: "broken", class: step.scenario.name, hinted: step.hinted, folder: worker.folder, channel, ...seen, missed, ms: answer.ms, text: answer.text });
        trace(index, step.scenario.name, channel, answer);
      }
    } finally {
      await worker.close();
    }
  };
  await Promise.all(Array.from({ length: Math.min(WORKERS, RUNS) }, (_, index) => work(index)));
  return summarize(name, records);
}

function summarize(name, records) {
  const broken = records.filter(({ kind }) => kind === "broken");
  const working = records.filter(({ kind }) => kind === "working");
  const count = (list, test) => list.filter(test).length;
  const classes = [...new Set(broken.map((record) => record.class))].map((label) => {
    const own = broken.filter((record) => record.class === label);
    return { class: label, runs: own.length, false_clean: count(own, (r) => r.clean), missed_codes: count(own, (r) => r.missed.length), complete: count(own, (r) => r.complete), not_complete: count(own, (r) => !r.complete), median_ms: Math.round(median(own.map(({ ms }) => ms))) };
  });
  const result = {
    ecosystem: name,
    runs: broken.length,
    by_channel: Object.fromEntries(CHANNELS.map((channel) => [channel, { runs: count(broken, (r) => r.channel === channel), false_clean: count(broken, (r) => r.channel === channel && r.clean) }])),
    by_folder: Object.fromEntries(["work", "build"].map((folder) => [folder, { runs: count(broken, (r) => r.folder === folder), false_clean: count(broken, (r) => r.folder === folder && r.clean) }])),
    with_hint: { runs: count(broken, (r) => r.hinted), false_clean: count(broken, (r) => r.hinted && r.clean) },
    false_clean: count(broken, (r) => r.clean),
    missed_codes: count(broken, (r) => r.missed.length),
    working_runs: working.length,
    false_alarms: count(working, (r) => r.complete && r.reported > 0),
    working_not_complete: count(working, (r) => !r.complete),
    answers_without_status: count(records, (r) => !r.declared),
    median_ms: Math.round(median(records.map(({ ms }) => ms))),
    p95_ms: Math.round(p95(records.map(({ ms }) => ms))),
    classes,
    examples: records.filter((r) => (r.kind === "broken" ? r.clean || r.missed.length : !r.complete || r.reported) || !r.declared).slice(0, 12).map(({ class: label, channel, text }) => ({ class: label, channel, text: text.slice(0, 400) })),
  };
  // Answering "partial" to everything would be honest but useless.
  result.pass = result.false_clean === 0 && result.missed_codes === 0 && result.false_alarms === 0 && result.answers_without_status === 0 && result.working_not_complete <= working.length * 0.02;
  return result;
}

// --- Regressions -----------------------------------------------------------------------------------
//
// Each one reproduces a way in which an answer was once clean although the code was broken, with a
// project of its own. Every round asks about the working code, breaks it and asks again.
//
// `warm` is asked about in every round while the code works, so that those files are open in the
// server. `frozen` gives all files the same time of modification, whatever is written to them, like
// tools that restore it or a file system that only knows full seconds. Together with an edit that
// keeps the size, nothing but the content tells that a file has changed.
//
// `concurrent` edits the code `editAfter` milliseconds into a check, and a bit later every round.
// With `followed`, two more checks begin right before and after the edit.
//
// `busy` makes every check take at least that many milliseconds, however fast the machine is, by
// passing `fresh` the amount of work. It is later than the last edit during a check by more than
// `ANSWER_DELAY_MS`. Otherwise checks end before the edit, and no answer is about the broken code.

const FROZEN_TIME = new Date("2026-01-01T00:00:00Z");

/** Answers are about the code at the time of the answer, give or take the end of the process. */
const ANSWER_DELAY_MS = 250;

/**
 * Keep the compiler busy after it has read all files. `seed` defeats caches. A single constant must not
 * take too long, or the compiler warns about it.
 */
const slowRust = (seed, copies = 1) => Array.from({ length: copies }, (_, copy) => `pub const SLOW_${copy}: u64 = {\n    let mut x = ${Math.abs(seed)}u64 + ${copy};\n    let mut i = 0;\n    while i < 100_000 {\n        x = x.wrapping_mul(31).wrapping_add(i);\n        i += 1;\n    }\n    x\n};\n`).join("");

const slowTypeScript = (seed, copies = 1) => `type Orders<T extends string, U extends string = T> = [T] extends [never] ? "" : U extends U ? \`\${U}\${Orders<Exclude<T, U>>}\` : never;\nexport type Slow = [${Array.from({ length: copies }, (_, copy) => `Orders<"a" | "b" | "c" | "d" | "e" | "f" | "g" | "${seed}-${copy}">`).join(", ")}];\n`;

const RUST_CRATE = (name) => `[package]\nname = "${name}"\nversion = "0.1.0"\nedition = "2021"\n`;
const RUST_MEMBERS = {
  "Cargo.toml": '[workspace]\nresolver = "2"\nmembers = ["a", "b"]\n',
  "a/Cargo.toml": RUST_CRATE("a"),
  "a/src/lib.rs": "pub fn a() -> i64 {\n    1\n}\n",
  "b/Cargo.toml": RUST_CRATE("b"),
  "b/src/lib.rs": "pub fn b() -> i64 {\n    2\n}\n",
  "b/tests/uses.rs": "#[test]\nfn uses() {\n    assert_eq!(b::b(), 2);\n}\n",
};
const TS_RATE = { fine: "export const rate: number = 12345;\n", broken: 'export const rate: string = "123";\n' };
const TS_RATE_USER = (from) => `import { rate } from "${from}";\n\nexport const price: number = rate;\n`;
const PY_RATE = { fine: "def rate(net: int) -> int:\n    return 100\n", broken: 'def rate(net: int) -> str:\n    return "a"\n' };
const PY_RATE_USER = "from rates import rate\n\nprice: int = rate(1)\n";
const withoutSources = ({ base }, suffix) => Object.fromEntries(Object.entries(base).filter(([name]) => !name.endsWith(suffix)));

const REGRESSIONS = [
  {
    ecosystem: "rust",
    name: "edit while the compiler runs for another check",
    base: { ...RUST.base, "src/lib.rs": "pub mod cart;\npub mod price;\npub mod slow;\n" },
    fresh: (seed, copies) => ({ "src/slow.rs": slowRust(seed, copies) }),
    busy: 1200,
    broken: rust("pub fn a(s: String) -> usize {\n    drop(s);\n    s.len()\n}"),
    target: "src/cart.rs",
    concurrent: true,
    followed: true,
    editAfter: 500,
  },
  {
    ecosystem: "rust",
    name: "edit of another file while its directory is checked",
    base: { ...RUST.base, "src/lib.rs": "pub mod cart;\npub mod price;\npub mod slow;\n" },
    fresh: (seed, copies) => ({ "src/slow.rs": slowRust(seed, copies) }),
    busy: 1300,
    broken: { "src/price.rs": RUST_PRICE.replace("net + net / 5", "let text = String::new();\n    drop(text);\n    text.len() as i64") },
    target: ".",
    concurrent: true,
    editAfter: 600,
  },
  ...["src", "src/build", "src/dist"].map((folder) => ({
    ecosystem: "typescript",
    name: `edit of a closed dependency in ${folder} during a check`,
    base: { ...withoutSources(TYPESCRIPT, ".ts"), [`${folder}/rates.ts`]: TS_RATE.fine, "src/user.ts": `import type { Slow } from "./slow";\n${TS_RATE_USER(`./${folder.slice(4)}/rates`.replace("//", "/"))}export const slow = (order: Slow): readonly string[] => order;\nexport const wrong = (order: Slow): Slow | 1 => order;\n` },
    fresh: (seed, copies) => ({ "src/slow.ts": slowTypeScript(seed, copies) }),
    busy: 800,
    broken: { [`${folder}/rates.ts`]: TS_RATE.broken },
    target: "src/user.ts",
    concurrent: true,
    editAfter: 100,
  })),
  { ecosystem: "rust", name: "workspace without git, error in a test of another crate", base: RUST_MEMBERS, broken: { "b/tests/uses.rs": '#[test]\nfn uses() {\n    let two: i64 = "2";\n    assert_eq!(b::b(), two);\n}\n' }, target: "." },
  { ecosystem: "rust", name: "workspace without git, errors in both crates", base: RUST_MEMBERS, broken: { "a/src/lib.rs": 'pub fn a() -> i64 {\n    "1"\n}\n', "b/src/lib.rs": "pub fn b() -> i64 {\n    missing\n}\n" }, target: "." },
  { ecosystem: "rust", name: "edit of the same size", base: { ...RUST.base, "src/price.rs": "pub fn total(net: i64) -> i64 {\n    net + 10\n}\n" }, broken: { "src/price.rs": 'pub fn total(net: i64) -> i64 {\n    net + ""\n}\n' }, target: "src/price.rs" },
  { ecosystem: "rust", name: "error without location in another target", base: { ...RUST.base, "src/bin/tool.rs": "fn main() {}\n" }, broken: { "src/bin/tool.rs": "#![no_std]\n#![no_main]\n" }, target: "src/cart.rs" },
  { ecosystem: "rust", name: "failing build script", base: { ...RUST.base, "build.rs": "fn main() {}\n" }, broken: { "build.rs": "fn main() {\n    std::process::exit(1);\n}\n" }, target: "src/cart.rs" },
  { ecosystem: "typescript", name: "function deleted that is still used", base: { ...withoutSources(TYPESCRIPT, ".ts"), "src/tax.ts": "export const due = tax();\n\n// Since 2026\n\nexport function tax(): number {\n  return 1;\n}\n" }, broken: { "src/tax.ts": "export const due = tax();\n" }, target: "src/tax.ts" },
  { ecosystem: "typescript", name: "same size and time, file itself", base: { ...withoutSources(TYPESCRIPT, ".ts"), "src/rates.ts": "export const rate: number = 12345;\n" }, broken: { "src/rates.ts": 'export const rate: number = "123";\n' }, target: "src/rates.ts", frozen: true },
  { ecosystem: "typescript", name: "same size and time, open dependency", base: { ...withoutSources(TYPESCRIPT, ".ts"), "src/rates.ts": TS_RATE.fine, "src/user.ts": TS_RATE_USER("./rates") }, broken: { "src/rates.ts": TS_RATE.broken }, target: "src/user.ts", warm: ["src/rates.ts"], frozen: true },
  { ecosystem: "typescript", name: "same size and time, closed dependency", base: { ...withoutSources(TYPESCRIPT, ".ts"), "src/rates.ts": TS_RATE.fine, "src/user.ts": TS_RATE_USER("./rates") }, broken: { "src/rates.ts": TS_RATE.broken }, target: "src/user.ts", frozen: true },
  { ecosystem: "typescript", name: "closed dependency", base: { ...withoutSources(TYPESCRIPT, ".ts"), "src/rates.ts": TS_RATE.fine, "src/user.ts": TS_RATE_USER("./rates") }, broken: { "src/rates.ts": TS_RATE.broken }, target: "src/user.ts" },
  { ecosystem: "typescript", name: "closed dependency below a folder named build", base: { ...withoutSources(TYPESCRIPT, ".ts"), "src/build/rates.ts": TS_RATE.fine, "src/user.ts": TS_RATE_USER("./build/rates") }, broken: { "src/build/rates.ts": TS_RATE.broken }, target: "src/user.ts" },
  { ecosystem: "typescript", name: "closed dependency below a folder named dist", base: { ...withoutSources(TYPESCRIPT, ".ts"), "src/dist/rates.ts": TS_RATE.fine, "src/user.ts": TS_RATE_USER("./dist/rates") }, broken: { "src/dist/rates.ts": TS_RATE.broken }, target: "src/user.ts" },
  { ecosystem: "python", name: "same size and time, file itself", base: { ...withoutSources(PYTHON, ".py"), "src/rates.py": "rate: int = 12345\n" }, broken: { "src/rates.py": 'rate: int = "123"\n' }, target: "src/rates.py", frozen: true },
  { ecosystem: "python", name: "same size and time, open dependency", base: { ...withoutSources(PYTHON, ".py"), "src/rates.py": PY_RATE.fine, "src/user.py": PY_RATE_USER }, broken: { "src/rates.py": PY_RATE.broken }, target: "src/user.py", warm: ["src/rates.py"], frozen: true },
  { ecosystem: "python", name: "same size and time, closed dependency", base: { ...withoutSources(PYTHON, ".py"), "src/rates.py": PY_RATE.fine, "src/user.py": PY_RATE_USER }, broken: { "src/rates.py": PY_RATE.broken }, target: "src/user.py", frozen: true },
  ...Object.entries(ECOSYSTEMS).flatMap(([ecosystem, { base, cases, target: main, user: target = main }]) => {
    const renamed = cases.find(({ name }) => name.startsWith("callee renamed"));
    const isSameSize = renamed && Object.entries(renamed.files).every(([name, text]) => text?.length === base[name]?.length);
    // These compilers themselves take a file with the same size and time for unchanged.
    const frozen = !["rust", "zig"].includes(ecosystem);
    if (!isSameSize) return [];
    const name = `same size${frozen ? " and time" : ""}, renamed callee`;
    // A server may only look at other files again if it is told to, and not with every edit.
    const edited = { [target]: (renamed.files[target] ?? base[target]).replace(/\n$/, " ") };
    return [
      { ecosystem, name, base, broken: renamed.files, target, frozen },
      { ecosystem, name: `${name} and edit`, base, broken: { ...renamed.files, ...edited }, target, frozen },
    ];
  }),
];

async function runRegression(regression, index, temp) {
  const ecosystem = ECOSYSTEMS[regression.ecosystem];
  if (Object.values(ecosystem.tools).some((file) => !file)) return null;
  const { target, frozen, fresh = () => ({}) } = regression;
  const scenario = { ...ecosystem, base: regression.base };
  const time = frozen ? FROZEN_TIME : undefined;
  const root = path.join(temp, `regression-${index}`);
  fs.mkdirSync(root);

  const oracle = new Worker(scenario, 98, root);
  oracle.write(fresh(0));
  await ecosystem.prepare?.(oracle.dir, oracle.toolEnv);
  assert.ok(!(await ecosystem.compile.call(ecosystem, oracle.dir, oracle.toolEnv)).rejected, `the compiler rejects the working code of: ${regression.name}`);
  oracle.write({ ...fresh(0), ...regression.broken });
  const truth = await ecosystem.compile.call(ecosystem, oracle.dir, oracle.toolEnv);
  assert.ok(truth.rejected, `the compiler accepts: ${regression.name}`);
  const isDirectory = target === ".";
  const located = truth.errors.filter(({ file }) => isDirectory || file === target);
  const expected = new Set(located.map(({ code }) => code).filter(Boolean));
  assert.ok(located.length || !regression.name.includes("renamed callee"), `no error in ${target}: ${regression.name}`);
  if (frozen || regression.name.includes("same size")) {
    for (const [name, text] of Object.entries(regression.broken)) assert.equal(text.length, regression.base[name].length, `${regression.name}: the edit changes the size`);
  }

  const worker = new Worker(scenario, index, root);
  const started = Date.now();
  const result = { ecosystem: regression.ecosystem, regression: regression.name, answers: 0, false_clean: 0, missed_codes: 0, false_alarms: 0, complete: 0, working_not_complete: 0, examples: [] };
  const judge = (answer, channel = "check") => {
    const seen = interpret(channel, answer, ecosystem);
    const missed = seen.complete && !seen.clean && [...expected].some((code) => !seen.codes.has(code));
    result.answers++;
    result.complete += Number(seen.complete);
    result.false_clean += Number(seen.clean);
    result.missed_codes += Number(missed);
    if ((seen.clean || missed) && result.examples.length < 3) result.examples.push(answer.text.slice(0, 400));
  };
  try {
    worker.write(fresh(0), time);
    await ecosystem.prepare?.(worker.dir, worker.toolEnv);
    const deadline = Date.now() + 120_000;
    while ((await worker.ask("check", target)).code !== 0 && Date.now() < deadline);
    let effort = 1;
    for (let attempt = 1; regression.busy && attempt <= 8; attempt++) {
      worker.write(fresh(-attempt, effort), time);
      const { ms } = await worker.ask("check", target);
      if (ms >= regression.busy) break;
      effort += Math.ceil((effort * (regression.busy - ms)) / ms);
    }
    for (let round = 1; round <= ROUNDS; round++) {
      const working = fresh(round, effort);
      worker.write(working, time);
      if (regression.concurrent) {
        const ask = async () => ({ ...(await worker.ask("check", target)), at: Date.now() });
        // This one makes the compiler read the working code.
        const asked = [ask()];
        await sleep(regression.editAfter + (round % 6) * 40);
        if (regression.followed) asked.push(ask());
        await sleep((round % 5) * 12);
        worker.write({ ...working, ...regression.broken }, time);
        const edited = Date.now();
        if (regression.followed) asked.push(ask());
        for (const answer of await Promise.all(asked)) if (answer.at > edited + ANSWER_DELAY_MS) judge(answer);
        continue;
      }
      for (const file of [...(regression.warm ?? []), target]) {
        const seen = interpret("check", await worker.ask("check", file), ecosystem);
        result.working_not_complete += Number(!seen.complete);
        result.false_alarms += Number(seen.complete && seen.reported > 0);
      }
      worker.write({ ...working, ...regression.broken }, time);
      judge(await worker.ask("check", target));
    }
  } finally {
    await worker.close();
  }
  result.seconds = Math.round((Date.now() - started) / 1000);
  // A few answers that happened to be late prove nothing.
  const needed = regression.busy ? ROUNDS / 2 : 1;
  result.pass = result.answers >= needed && result.false_clean === 0 && result.missed_codes === 0 && result.false_alarms === 0;
  return result;
}

/** Runs `count` of the tasks at a time and returns their results in order. */
async function inTurns(tasks, count) {
  const results = [];
  let next = 0;
  const work = async () => {
    for (let index; (index = next++) < tasks.length; ) results[index] = await tasks[index]();
  };
  await Promise.all(Array.from({ length: count }, work));
  return results;
}

const temp = fs.mkdtempSync(path.join(os.tmpdir(), "callwake-truth-"));
let results = [];
let regressions = [];
let version;
try {
  version = (await exec(BINARY, ["--version"], { cwd: temp, env: process.env })).stdout.trim();
  const names = opt.only.split(",");
  for (const name of names) if (!ECOSYSTEMS[name]) throw new Error(`unknown ecosystem ${name}`);
  const suites = opt.suite.split(",");
  if (suites.includes("cases")) results = (await Promise.all(names.map((name) => runEcosystem(name, temp)))).filter(Boolean);
  if (suites.includes("regressions")) {
    const tasks = REGRESSIONS.filter(({ ecosystem, name }) => names.includes(ecosystem) && name.includes(opt.match)).map((regression, index) => () => runRegression(regression, index, temp));
    regressions = (await inTurns(tasks, WORKERS)).filter(Boolean);
  }
} finally {
  unlinkAfter.forEach(unlinkPackages);
  if (RUNTIME) fs.rmSync(RUNTIME, { recursive: true, force: true });
  // Servers may take a moment to let go of their directories.
  try {
    fs.rmSync(temp, { recursive: true, force: true, maxRetries: 20, retryDelay: 250 });
  } catch (err) {
    console.error(`could not delete ${temp}: ${err.message}`);
  }
}

for (const result of results) {
  console.log(`\n${result.ecosystem} (${version}): ${result.pass ? "PASS" : "FAIL"}`);
  console.log(`  ${result.runs} runs on broken code: ${result.false_clean} false clean, ${result.missed_codes} complete answers without an error the compiler has`);
  console.log(`  ${result.working_runs} runs on working code: ${result.false_alarms} false alarms, ${result.working_not_complete} not complete`);
  console.log(`  ${result.answers_without_status} answers without a consistent status, median ${result.median_ms} ms, p95 ${result.p95_ms} ms`);
  console.log(`  false clean by channel: ${CHANNELS.map((c) => `${c} ${result.by_channel[c].false_clean}/${result.by_channel[c].runs}`).join(", ")}`);
  console.log(`  false clean below a folder named build: ${result.by_folder.build.false_clean}/${result.by_folder.build.runs}, with a hint in the file: ${result.with_hint.false_clean}/${result.with_hint.runs}`);
  for (const row of result.classes) {
    console.log(`    ${row.class.padEnd(40)} runs ${String(row.runs).padStart(3)}  false clean ${String(row.false_clean).padStart(3)}  missed ${String(row.missed_codes).padStart(3)}  complete ${String(row.complete).padStart(3)}  partial, stale or unavailable ${String(row.not_complete).padStart(3)}  median ${row.median_ms} ms`);
  }
}
if (regressions.length) console.log(`\nregressions (${version}): ${regressions.every(({ pass }) => pass) ? "PASS" : "FAIL"}`);
for (const row of regressions) {
  console.log(`  ${row.pass ? "pass" : "FAIL"}  ${`${row.ecosystem}: ${row.regression}`.padEnd(68)} answers ${String(row.answers).padStart(3)}  false clean ${String(row.false_clean).padStart(3)}  missed ${String(row.missed_codes).padStart(3)}  complete ${String(row.complete).padStart(3)}  false alarms ${row.false_alarms}  working code not complete ${row.working_not_complete}  ${row.seconds} s`);
}
if (opt.json) fs.writeFileSync(opt.json, `${JSON.stringify({ version, hardware: hardware(), results, regressions }, null, 2)}\n`);
const outcomes = [...results, ...regressions];
process.exitCode = outcomes.length === 0 ? 2 : outcomes.every(({ pass }) => pass) ? 0 : 1;
