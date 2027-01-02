// The languages that came with callwake 1.3, for `truth-harness.mjs`: a small project in each, ways to
// break it, and the official tool that tells whether it is broken.
//
// `warnings` means that the language server only warns about some of these errors, so that warnings count
// as reports. With `noHook` the hook is not asked, because it leaves out what is no more than a warning.
import fs from "node:fs";
import path from "node:path";

/** Returns the cases that make sense in any language, from the files of a cart that uses prices. */
function usual({ cart, price, name, changed, renamed, deleted, fee, target, folder, main, brokenMain, config, inProject = false }) {
  const own = (body) => ({ [cart.file]: cart.with(body) });
  return [
    { name: "undefined name", files: own(name.undefined) },
    ...(name.mismatch ? [{ name: "mismatched types", files: own(name.mismatch) }] : []),
    ...(name.argument ? [{ name: "missing argument", files: own(name.argument) }] : []),
    { name: "syntax error", files: own(name.syntax) },
    ...(changed ? [{ name: "callee changed, caller asked", files: { [price.file]: changed } }] : []),
    ...(deleted === undefined ? [] : [{ name: "callee deleted, caller asked", files: { [price.file]: null, ...deleted }, project: inProject }]),
    ...(fee ? [{ name: "new callee, caller asked", files: { [fee.file]: fee.text, ...own(fee.use) } }] : []),
    { name: "error in one file, directory", files: own(name.undefined), target: folder, directory: true },
    ...(changed ? [{ name: "callee changed, directory", files: { [price.file]: changed }, target: folder, directory: true }] : []),
    ...(renamed ? [{ name: "callee renamed, dependents asked", files: { [price.file]: renamed }, target: price.file, dependents: true }] : []),
    ...(brokenMain ? [{ name: "error at the start, asked there", files: { [main]: brokenMain }, target: main }] : []),
    // Nothing may look clean then, although the error is not in the file that is asked about.
    ...(config ? [{ name: "broken project file", files: config, project: true }] : []),
  ].map((scenario) => (scenario.target ? scenario : { ...scenario, target }));
}

/** Returns where `matches` are, each with the file, and perhaps a code. */
const places = (dir, matches) =>
  matches.map(({ file, code = null }) => {
    const full = path.resolve(dir, file);
    const real = fs.existsSync(full) ? fs.realpathSync.native(full) : full;
    return { file: path.relative(fs.realpathSync.native(dir), real).replaceAll("\\", "/"), code };
  });

export function languages({ find, findCommand, findFile, exec, windows }) {
  // --- Dart ---
  const DART_CART = "import 'price.dart';\n\nclass Cart {\n  final List<int> _items = [];\n\n  void add(int item) => _items.add(item);\n\n  int sum() => _items.fold(0, (all, item) => all + total(item));\n}\n";
  const DART_PRICE = "int total(int net) => net + net ~/ 5;\n";
  const dart = {
    tools: { dart: find("dart") },
    base: {
      "pubspec.yaml": "name: shop\nenvironment:\n  sdk: ^3.0.0\n",
      "lib/cart.dart": DART_CART,
      "lib/price.dart": DART_PRICE,
      "bin/main.dart": "import 'package:shop/cart.dart';\n\nvoid main() {\n  final cart = Cart()..add(100);\n  print(cart.sum());\n}\n",
    },
    target: "lib/cart.dart",
    hint: "\nvoid _unused() {}\n",
    cases: [
      ...usual({
        cart: { file: "lib/cart.dart", with: (body) => `${DART_CART}\n${body}\n` },
        price: { file: "lib/price.dart" },
        name: { undefined: "int a() => missing;", mismatch: "int a() => 'text';", argument: "final a = total();", syntax: "int a( => 1;" },
        changed: DART_PRICE.replace("int net)", "int net, int tax)"),
        renamed: DART_PRICE.replace("total", "gross"),
        deleted: {},
        fee: { file: "lib/fee.dart", text: "int fee(int net, int tax) => net + tax;\n", use: "final a = fee(1);" },
        target: "lib/cart.dart",
        folder: "lib",
        main: "bin/main.dart",
        brokenMain: "import 'package:shop/cart.dart';\n\nvoid main() {\n  Cart().add('x');\n}\n",
      }),
      { name: "null where none may be", files: { "lib/cart.dart": `${DART_CART}\nint a(String? text) => text.length;\n` } },
      { name: "unknown import", files: { "lib/cart.dart": `import 'nowhere.dart';\n${DART_CART}` } },
      { name: "missing case", files: { "lib/cart.dart": `${DART_CART}\nenum Kind { net, gross }\n\nint a(Kind kind) => switch (kind) { Kind.net => 1 };\n` } },
    ],
    prepare(dir, env) {
      return exec(this.tools.dart, ["pub", "get", "--offline"], { cwd: dir, env });
    },
    async compile(dir, env) {
      const done = await exec(this.tools.dart, ["analyze", "--format=machine"], { cwd: dir, env });
      const found = [...`${done.stdout}${done.stderr}`.matchAll(/^ERROR\|\w+\|(\w+)\|(.+?)\|\d+\|\d+\|\d+\|/gm)];
      return { rejected: found.length > 0, errors: places(dir, found.map(([, code, file]) => ({ file: file.replaceAll("\\\\", "\\"), code: code.toLowerCase() }))) };
    },
  };

  // --- PHP ---
  const PHP_CART = "<?php\n\ndeclare(strict_types=1);\n\nnamespace Shop;\n\nfinal class Cart\n{\n    /** @var list<int> */\n    private array $items = [];\n\n    public function add(int $item): void\n    {\n        $this->items[] = $item;\n    }\n\n    public function sum(): int\n    {\n        $sum = 0;\n        foreach ($this->items as $item) {\n            $sum += Price::total($item);\n        }\n        return $sum;\n    }\n}\n";
  const PHP_PRICE = "<?php\n\ndeclare(strict_types=1);\n\nnamespace Shop;\n\nfinal class Price\n{\n    public static function total(int $net): int\n    {\n        return $net + intdiv($net, 5);\n    }\n}\n";
  const php = {
    tools: { php: find("php"), phpstan: findFile("phpstan.phar"), phpantom_lsp: find("phpantom_lsp") },
    warnings: true,
    base: {
      "composer.json": '{ "name": "shop/shop", "autoload": { "psr-4": { "Shop\\\\": "src/" } } }\n',
      "phpstan.neon": "parameters:\n  level: 5\n  paths: [src, bin]\n  scanDirectories: [src]\n",
      "src/Cart.php": PHP_CART,
      "src/Price.php": PHP_PRICE,
      "bin/main.php": "<?php\n\ndeclare(strict_types=1);\n\nuse Shop\\Cart;\n\n$cart = new Cart();\n$cart->add(100);\necho $cart->sum();\n",
    },
    target: "src/Cart.php",
    hint: "\n// Nothing else is in here.\n",
    cases: [
      ...usual({
        cart: { file: "src/Cart.php", with: (body) => `${PHP_CART}\n${body}\n` },
        price: { file: "src/Price.php" },
        name: { undefined: "function a(): int { return missing(1); }", mismatch: "function a(): int { return Price::total('text'); }", argument: "function a(): int { return Price::total(); }", syntax: "function a( { return 1; }" },
        renamed: PHP_PRICE.replace("total", "gross"),
        deleted: {},
        fee: { file: "src/Fee.php", text: "<?php\n\nnamespace Shop;\n\nfinal class Fee\n{\n    public static function fee(int $net): int\n    {\n        return $net;\n    }\n}\n", use: "function a(): int { return Fee::fees(1); }" },
        target: "src/Cart.php",
        folder: "src",
        main: "bin/main.php",
        brokenMain: "<?php\n\nuse Shop\\Cart;\n\n$cart = new Cart();\n$cart->put(100);\n",
      }),
      { name: "unknown class", files: { "src/Cart.php": `${PHP_CART}\nfunction a(): object { return new Basket(); }\n` } },
      { name: "method renamed, caller asked", files: { "src/Price.php": PHP_PRICE.replace("total", "gross") } },
    ],
    async compile(dir, env) {
      const done = await exec(this.tools.php, [this.tools.phpstan, "analyse", "--no-progress", "--error-format=raw", "--memory-limit=1G"], { cwd: dir, env: { ...env, TMP: path.dirname(dir), TEMP: path.dirname(dir), TMPDIR: path.dirname(dir) } });
      const found = [...done.stdout.matchAll(/^(.+?\.php):\d+:/gm)];
      return { rejected: done.code !== 0, errors: places(dir, found.map(([, file]) => ({ file }))) };
    },
  };

  // --- Lua ---
  const LUA_CART = 'local price = require("shop.price")\n\n---@class Cart\n---@field items integer[]\nlocal Cart = {}\nCart.__index = Cart\n\n---@return Cart\nfunction Cart.new()\n  return setmetatable({ items = {} }, Cart)\nend\n\n---@param item integer\nfunction Cart:add(item)\n  self.items[#self.items + 1] = item\nend\n\n---@return integer\nfunction Cart:sum()\n  local sum = 0\n  for _, item in ipairs(self.items) do\n    sum = sum + price.total(item)\n  end\n  return sum\nend\n';
  const LUA_PRICE = "---@class Price\nlocal M = {}\n\n---@param net integer\n---@return integer\nfunction M.total(net)\n  return net + net // 5\nend\n\nreturn M\n";
  const lua = {
    tools: { "lua-language-server": findFile(windows ? "lua-language-server.exe" : "lua-language-server") },
    warnings: true,
    base: {
      ".luarc.json": '{ "runtime.version": "Lua 5.4", "workspace.library": [] }\n',
      "shop/cart.lua": `${LUA_CART}\nreturn Cart\n`,
      "shop/price.lua": LUA_PRICE,
      "main.lua": 'local Cart = require("shop.cart")\n\nlocal cart = Cart.new()\ncart:add(100)\nprint(cart:sum())\n',
    },
    target: "shop/cart.lua",
    hint: "-- Nothing comes after this.\n",
    cases: usual({
      cart: { file: "shop/cart.lua", with: (body) => `${LUA_CART}\n${body}\n\nreturn Cart\n` },
      price: { file: "shop/price.lua" },
      name: { undefined: "function Cart.a()\n  return missing\nend", mismatch: 'function Cart.a()\n  return price.total("text")\nend', argument: "function Cart.a()\n  return price.total()\nend", syntax: "function Cart.a(\n  return 1\nend" },
      changed: LUA_PRICE.replace("---@return", "---@param tax integer\n---@return").replace("(net)", "(net, tax)"),
      renamed: LUA_PRICE.replace("M.total", "M.gross"),
      target: "shop/cart.lua",
      folder: "shop",
      main: "main.lua",
      brokenMain: 'local Cart = require("shop.cart")\n\nlocal cart = Cart.new()\ncart:add("x")\n',
    }),
    async compile(dir, env) {
      const log = path.join(dir, "..", "lua-log");
      const report = path.join(log, "check.json");
      fs.rmSync(report, { force: true });
      await exec(this.tools["lua-language-server"], [`--check=${dir}`, "--checklevel=Warning", "--check_format=json", `--logpath=${log}`, `--check_out_path=${report}`], { cwd: dir, env });
      const found = fs.existsSync(report) ? JSON.parse(fs.readFileSync(report, "utf8") || "{}") : {};
      const problems = Object.entries(found).flatMap(([uri, list]) => (Array.isArray(list) ? list : Object.values(list)).map(({ code }) => ({ file: decodeURIComponent(uri.replace(windows ? /^file:\/\/\// : /^file:\/\//, "")), code })));
      return { rejected: problems.length > 0, errors: places(dir, problems) };
    },
  };

  // --- Luau ---
  const LUAU_CART = '--!strict\nlocal price = require("./price")\n\nlocal Cart = {}\n\nfunction Cart.sum(items: { number }): number\n\tlocal sum = 0\n\tfor _, item in items do\n\t\tsum += price.total(item)\n\tend\n\treturn sum\nend\n';
  const LUAU_PRICE = "--!strict\nlocal M = {}\n\nfunction M.total(net: number): number\n\treturn net + net // 5\nend\n\nreturn M\n";
  const luau = {
    tools: { "luau-analyze": find("luau-analyze"), "luau-lsp": find("luau-lsp") },
    base: {
      ".luaurc": '{ "languageMode": "strict" }\n',
      "shop/cart.luau": `${LUAU_CART}\nreturn Cart\n`,
      "shop/price.luau": LUAU_PRICE,
      "main.luau": '--!strict\nlocal Cart = require("./shop/cart")\n\nprint(Cart.sum({ 100 }))\n',
    },
    target: "shop/cart.luau",
    hint: "-- Nothing comes after this.\n",
    cases: usual({
      cart: { file: "shop/cart.luau", with: (body) => `${LUAU_CART}\n${body}\n\nreturn Cart\n` },
      price: { file: "shop/price.luau" },
      name: { undefined: "function Cart.a()\n\treturn missing\nend", mismatch: 'function Cart.a(): number\n\treturn price.total("text")\nend', argument: "function Cart.a(): number\n\treturn price.total()\nend", syntax: "function Cart.a(\n\treturn 1\nend" },
      changed: LUAU_PRICE.replace("net: number)", "net: number, tax: number)"),
      renamed: LUAU_PRICE.replace("M.total", "M.gross"),
      deleted: {},
      target: "shop/cart.luau",
      folder: "shop",
      main: "main.luau",
      brokenMain: '--!strict\nlocal Cart = require("./shop/cart")\n\nprint(Cart.sum({ "x" }))\n',
    }),
    async compile(dir, env) {
      const files = ["main.luau", ...fs.readdirSync(path.join(dir, "shop")).map((name) => `shop/${name}`)];
      const done = await exec(this.tools["luau-analyze"], files, { cwd: dir, env });
      const found = [...`${done.stdout}${done.stderr}`.matchAll(/^(.+?\.luau)[(:]\d+[,:]\d+.*?: (?:TypeError|SyntaxError)/gm)];
      return { rejected: found.length > 0, errors: places(dir, found.map(([, file]) => ({ file }))) };
    },
  };

  // --- Elixir ---
  const EX_CART = "defmodule Shop.Cart do\n  alias Shop.Price\n\n  def sum(items) do\n    Enum.reduce(items, 0, fn item, all -> all + Price.total(item) end)\n  end\n";
  const EX_PRICE = "defmodule Shop.Price do\n  def total(net) when is_integer(net), do: net + div(net, 5)\nend\n";
  const elixir = {
    tools: { mix: findFile("mix"), erl: find("erl"), expert: find("expert") },
    trusted: true,
    warnings: true,
    base: {
      "mix.exs": 'defmodule Shop.MixProject do\n  use Mix.Project\n\n  def project, do: [app: :shop, version: "0.1.0", elixir: "~> 1.15"]\nend\n',
      "lib/cart.ex": `${EX_CART}end\n`,
      "lib/price.ex": EX_PRICE,
      "lib/main.ex": "defmodule Shop.Main do\n  def run, do: Shop.Cart.sum([100])\nend\n",
    },
    target: "lib/cart.ex",
    hint: "\n# Nothing comes after this.\n",
    cases: [
      ...usual({
        cart: { file: "lib/cart.ex", with: (body) => `${EX_CART}\n${body}\nend\n` },
        price: { file: "lib/price.ex" },
        name: { undefined: "  def a, do: missing", mismatch: '  def a, do: Price.total("text")', argument: "  def a, do: Price.total()", syntax: "  def a( do\n  end" },
        changed: EX_PRICE.replace("(net)", "(net, _tax)"),
        renamed: EX_PRICE.replace("total", "gross"),
        deleted: {},
        fee: { file: "lib/fee.ex", text: "defmodule Shop.Fee do\n  def fee(net, tax), do: net + tax\nend\n", use: "  def a, do: Shop.Fee.fee(1)" },
        target: "lib/cart.ex",
        folder: "lib",
        main: "lib/main.ex",
        brokenMain: "defmodule Shop.Main do\n  def run, do: Shop.Cart.sums([100])\nend\n",
        config: { "mix.exs": "defmodule Shop.MixProject do\n  use Mix.Project\n\n  def project, do: [app: :shop, version:\nend\n" },
      }),
    ],
    async compile(dir, env) {
      // On Windows, `mix` is a script that only a shell can start.
      const lib = path.join(path.dirname(this.tools.mix), "..", "lib");
      const start = windows ? [this.tools.erl, "-noshell", "-elixir_root", lib, "-pa", path.join(lib, "elixir", "ebin"), "-s", "elixir", "start_cli", "-extra", this.tools.mix] : [this.tools.mix];
      const done = await exec(start[0], [...start.slice(1), "compile", "--force", "--return-errors", "--no-color"], { cwd: dir, env: { ...env, MIX_BUILD_PATH: path.join(dir, "..", "mix-build"), NO_COLOR: "1" } });
      const output = `${done.stdout}${done.stderr}`;
      const found = [...output.matchAll(/(?:└─|^\*\* \(.+?\)) (lib[\\/]\w+\.ex):\d+/gm)];
      return { rejected: done.code !== 0 || found.length > 0, errors: places(dir, found.map(([, file]) => ({ file }))) };
    },
  };

  // --- Vue and Svelte ---
  const TS_CONFIG = (include) => `{\n  "compilerOptions": { "strict": true, "noEmit": true, "target": "es2022", "module": "esnext", "moduleResolution": "bundler", "lib": ["es2022", "dom"], "types": [], "skipLibCheck": true },\n  "include": ["${include}"]\n}\n`;
  const TS_PRICE = "export function total(net: number): number {\n  return net + Math.floor(net / 5);\n}\n";
  /** Packages are far too many to copy, and every project only reads them. */
  const link = (modules) => (dir) => {
    const target = path.join(dir, "node_modules");
    if (!fs.existsSync(target)) fs.symlinkSync(modules, target, "junction");
  };
  const packages = (name, tool) => {
    const found = findFile(path.join("node_modules", name, "package.json")) ?? findFile(path.join("..", name, "package.json")) ?? findFile(path.join("..", "lib", "node_modules", name, "package.json"));
    const modules = found && path.resolve(path.dirname(found), "..");
    return modules && fs.existsSync(path.join(modules, tool)) ? modules : null;
  };
  const VUE_MODULES = packages("vue", "vue-tsc/bin/vue-tsc.js");
  const VUE_PAGE = (script, template) => `<script setup lang="ts">\nimport { total } from "./price";\nimport Row from "./Row.vue";\n\nconst props = defineProps<{ net: number }>();\n${script}</script>\n\n<template>\n  <p>{{ total(props.net) }}</p>\n  ${template}\n</template>\n`;
  const VUE_ROW = '<script setup lang="ts">\ndefineProps<{ price: number; label?: string }>();\ndefineEmits<{ chosen: [price: number] }>();\n</script>\n\n<template>\n  <span>{{ label }}: {{ price.toFixed(2) }}</span>\n</template>\n';
  const ROW = '<Row :price="total(1)" />';
  const vue = {
    tools: { "vue-tsc": VUE_MODULES && path.join(VUE_MODULES, "vue-tsc/bin/vue-tsc.js"), "vue-language-server": findCommand("vue-language-server")?.[0], vtsls: findCommand("vtsls")?.[0] },
    trusted: true,
    base: {
      "package.json": '{ "name": "shop", "type": "module", "dependencies": { "vue": "3" } }\n',
      "tsconfig.json": TS_CONFIG("src"),
      "src/price.ts": TS_PRICE,
      "src/Row.vue": VUE_ROW,
      "src/Page.vue": VUE_PAGE("", ROW),
      "src/main.ts": 'import { createApp } from "vue";\nimport Page from "./Page.vue";\n\ncreateApp(Page, { net: 100 }).mount("#app");\n',
    },
    target: "src/Page.vue",
    hint: "\n<!-- Nothing comes after this. -->\n",
    cases: [
      { name: "undefined name in the script", files: { "src/Page.vue": VUE_PAGE("const a = missing;\n", ROW) } },
      { name: "mismatched types in the script", files: { "src/Page.vue": VUE_PAGE('const a: number = "text";\n', ROW) } },
      { name: "undefined name in the template", files: { "src/Page.vue": VUE_PAGE("", "<b>{{ missing }}</b>") } },
      { name: "wrong argument in the template", files: { "src/Page.vue": VUE_PAGE("", '<b>{{ total("x") }}</b>') } },
      { name: "wrong property of a component", files: { "src/Page.vue": VUE_PAGE("", `<Row :price="'x'" />`) } },
      { name: "missing property of a component", files: { "src/Page.vue": VUE_PAGE("", "<Row />") } },
      { name: "wrong handler of an event", files: { "src/Page.vue": VUE_PAGE("", '<Row :price="1" @chosen="(a: string) => a" />') } },
      { name: "syntax error in the script", files: { "src/Page.vue": VUE_PAGE("const a = (;\n", ROW) } },
      { name: "callee changed, component asked", files: { "src/price.ts": TS_PRICE.replace("net: number)", "net: number, tax: number)") } },
      { name: "property renamed, user asked", files: { "src/Row.vue": VUE_ROW.replaceAll("price", "cost") } },
      { name: "component deleted, user asked", files: { "src/Row.vue": null } },
      { name: "wrong property, asked in a script", files: { "src/main.ts": 'import { createApp, h } from "vue";\nimport Page from "./Page.vue";\n\ncreateApp(h(Page, { net: "x" })).mount("#app");\n' }, target: "src/main.ts" },
      { name: "error in one component, directory", files: { "src/Page.vue": VUE_PAGE("", "<b>{{ missing }}</b>") }, target: "src", directory: true },
      { name: "property renamed, dependents asked", files: { "src/Row.vue": VUE_ROW.replaceAll("price", "cost") }, target: "src/Row.vue", dependents: true },
      { name: "callee renamed, dependents asked", files: { "src/price.ts": TS_PRICE.replace("total", "gross") }, target: "src/price.ts", dependents: true },
      { name: "broken tsconfig", files: { "tsconfig.json": TS_CONFIG("src").replace("true", "tru") }, project: true },
      { name: "extended tsconfig missing", files: { "tsconfig.json": TS_CONFIG("src").replace("{", '{ "extends": "./missing.json",') }, project: true },
    ],
    prepare: link(VUE_MODULES),
    async compile(dir, env) {
      const done = await exec(process.execPath, [this.tools["vue-tsc"], "--noEmit", "--pretty", "false"], { cwd: dir, env });
      const found = [...done.stdout.matchAll(/^(\S.*?)\(\d+,\d+\): error TS(\d+):/gm)];
      return { rejected: done.code !== 0, errors: places(dir, found.map(([, file, code]) => ({ file, code }))) };
    },
  };

  const SVELTE_MODULES = packages("svelte", "svelte-check/bin/svelte-check");
  const SVELTE_PAGE = (script, markup) => `<script lang="ts">\n  import { total } from "./price";\n  import Row from "./Row.svelte";\n\n  let { net }: { net: number } = $props();\n${script}</script>\n\n<p>{total(net)}</p>\n${markup}\n`;
  const SVELTE_ROW = '<script lang="ts">\n  let { price, label = "" }: { price: number; label?: string } = $props();\n</script>\n\n<span>{label}: {price.toFixed(2)}</span>\n';
  const SVELTE_USE = "<Row price={total(1)} />";
  const svelte = {
    tools: { "svelte-check": SVELTE_MODULES && path.join(SVELTE_MODULES, "svelte-check/bin/svelte-check"), svelteserver: findCommand("svelteserver")?.[0], vtsls: findCommand("vtsls")?.[0] },
    trusted: true,
    base: {
      "package.json": '{ "name": "shop", "type": "module", "devDependencies": { "svelte": "5" } }\n',
      "tsconfig.json": TS_CONFIG("src"),
      "src/price.ts": TS_PRICE,
      "src/Row.svelte": SVELTE_ROW,
      "src/Page.svelte": SVELTE_PAGE("", SVELTE_USE),
      "src/main.ts": 'import { mount } from "svelte";\nimport Page from "./Page.svelte";\n\nmount(Page, { target: document.body, props: { net: 100 } });\n',
    },
    target: "src/Page.svelte",
    hint: "\n<!-- Nothing comes after this. -->\n",
    cases: [
      { name: "undefined name in the script", files: { "src/Page.svelte": SVELTE_PAGE("  const a = missing;\n", SVELTE_USE) } },
      { name: "mismatched types in the script", files: { "src/Page.svelte": SVELTE_PAGE('  const a: number = "text";\n', SVELTE_USE) } },
      { name: "undefined name in the markup", files: { "src/Page.svelte": SVELTE_PAGE("", "<b>{missing}</b>") } },
      { name: "wrong argument in the markup", files: { "src/Page.svelte": SVELTE_PAGE("", '<b>{total("x")}</b>') } },
      { name: "wrong property of a component", files: { "src/Page.svelte": SVELTE_PAGE("", '<Row price={"x"} />') } },
      { name: "missing property of a component", files: { "src/Page.svelte": SVELTE_PAGE("", "<Row />") } },
      { name: "syntax error in the markup", files: { "src/Page.svelte": SVELTE_PAGE("", "{#if net}<b>") } },
      { name: "error of the compiler", files: { "src/Page.svelte": SVELTE_PAGE("  function make() {\n    return $state(1);\n  }\n", `${SVELTE_USE}{make()}`) } },
      { name: "callee changed, component asked", files: { "src/price.ts": TS_PRICE.replace("net: number)", "net: number, tax: number)") } },
      { name: "property renamed, user asked", files: { "src/Row.svelte": SVELTE_ROW.replaceAll("price", "cost") } },
      { name: "component deleted, user asked", files: { "src/Row.svelte": null } },
      { name: "wrong property, asked in a script", files: { "src/main.ts": 'import { mount } from "svelte";\nimport Page from "./Page.svelte";\n\nmount(Page, { target: document.body, props: { net: "x" } });\n' }, target: "src/main.ts" },
      { name: "error in one component, directory", files: { "src/Page.svelte": SVELTE_PAGE("", "<b>{missing}</b>") }, target: "src", directory: true },
      { name: "property renamed, dependents asked", files: { "src/Row.svelte": SVELTE_ROW.replaceAll("price", "cost") }, target: "src/Row.svelte", dependents: true },
      { name: "callee renamed, dependents asked", files: { "src/price.ts": TS_PRICE.replace("total", "gross") }, target: "src/price.ts", dependents: true },
      { name: "broken tsconfig", files: { "tsconfig.json": TS_CONFIG("src").replace("true", "tru") }, project: true },
      { name: "extended tsconfig missing", files: { "tsconfig.json": TS_CONFIG("src").replace("{", '{ "extends": "./missing.json",') }, project: true },
    ],
    prepare: link(SVELTE_MODULES),
    async compile(dir, env) {
      const done = await exec(process.execPath, [this.tools["svelte-check"], "--output", "machine"], { cwd: dir, env });
      const found = [...done.stdout.matchAll(/^\d+ ERROR "(.+?)" \d+:\d+ /gm)];
      return { rejected: done.code !== 0, errors: places(dir, found.map(([, file]) => ({ file: file.replaceAll("\\\\", "\\") }))) };
    },
  };

  // --- Zig ---
  const ZIG_CART = 'const price = @import("price.zig");\n\npub fn sum(items: []const i64) i64 {\n    var all: i64 = 0;\n    for (items) |item| all += price.total(item);\n    return all;\n}\n';
  const ZIG_PRICE = "pub fn total(net: i64) i64 {\n    return net + @divTrunc(net, 5);\n}\n";
  const ZIG_MAIN = (body) => `const std = @import("std");\nconst cart = @import("cart.zig");\n\npub fn main() void {\n    std.debug.print("{d}\\n", .{cart.sum(&.{100})});\n${body}}\n`;
  const zig = {
    tools: { zig: find("zig"), zls: find("zls") },
    trusted: true,
    base: {
      "build.zig": 'const std = @import("std");\n\npub fn build(b: *std.Build) void {\n    const exe = b.addExecutable(.{\n        .name = "shop",\n        .root_module = b.createModule(.{\n            .root_source_file = b.path("src/main.zig"),\n            .target = b.standardTargetOptions(.{}),\n            .optimize = b.standardOptimizeOption(.{}),\n        }),\n    });\n    b.installArtifact(exe);\n}\n',
      "src/main.zig": ZIG_MAIN(""),
      "src/cart.zig": ZIG_CART,
      "src/price.zig": ZIG_PRICE,
    },
    target: "src/cart.zig",
    hint: "\n// Nothing comes after this.\n",
    cases: [
      ...usual({
        // Zig only looks at what is used, so these are used at compile time.
        cart: { file: "src/cart.zig", with: (body) => `${ZIG_CART}\n${body}\n\ncomptime {\n    _ = &a;\n}\n` },
        price: { file: "src/price.zig" },
        name: { undefined: "pub fn a() i64 {\n    return missing;\n}", mismatch: 'pub fn a() i64 {\n    return "text";\n}', argument: "pub fn a() i64 {\n    return price.total();\n}", syntax: "pub fn a( i64 {\n    return 1;\n}" },
        changed: ZIG_PRICE.replace("net: i64)", "net: i64, _: i64)"),
        renamed: ZIG_PRICE.replace("total", "gross"),
        deleted: {},
        // The compiler puts the error at the start of the missing file.
        inProject: true,
        fee: { file: "src/fee.zig", text: "pub fn fee(net: i64, tax: i64) i64 {\n    return net + tax;\n}\n", use: 'pub fn a() i64 {\n    return @import("fee.zig").fee(1);\n}' },
        target: "src/cart.zig",
        folder: "src",
        main: "src/main.zig",
        brokenMain: ZIG_MAIN('    _ = cart.sum("x");\n'),
        config: { "build.zig": "pub fn build(b: *std.Build) void {\n" },
      }),
      { name: "unused variable", files: { "src/cart.zig": `${ZIG_CART}\npub fn a() void {\n    const b = 1;\n}\n` } },
    ],
    async compile(dir, env) {
      const done = await exec(this.tools.zig, ["build", "--cache-dir", path.join(dir, "..", "zig-cache"), "--prefix", path.join(dir, "..", "zig-out")], { cwd: dir, env });
      const found = [...done.stderr.matchAll(/^(.+?\.zig):\d+:\d+: error: /gm)];
      return { rejected: done.code !== 0, errors: places(dir, found.map(([, file]) => ({ file }))) };
    },
  };

  // --- Scala ---
  const SC = "src/main/scala/shop";
  const SC_CART = "package shop\n\nclass Cart:\n  private var items = List.empty[Int]\n\n  def add(item: Int): Unit = items = item :: items\n\n  def sum: Int = items.map(total).sum\n";
  const SC_PRICE = "package shop\n\ndef total(net: Int): Int = net + net / 5\n";
  const scala = {
    tools: { "scala-cli": find("scala-cli"), metals: findFile(windows ? "metals.bat" : "metals"), java: find("java") },
    trusted: true,
    base: {
      "build.sbt": 'ThisBuild / scalaVersion := "3.3.7"\n\nlazy val root = project.in(file("."))\n',
      "project/build.properties": "sbt.version=1.11.7\n",
      [`${SC}/Cart.scala`]: SC_CART,
      [`${SC}/Price.scala`]: SC_PRICE,
      [`${SC}/Main.scala`]: "package shop\n\n@main def run(): Unit =\n  val cart = Cart()\n  cart.add(100)\n  println(cart.sum)\n",
    },
    target: `${SC}/Cart.scala`,
    hint: "\n// Nothing comes after this.\n",
    cases: [
      ...usual({
        cart: { file: `${SC}/Cart.scala`, with: (body) => `${SC_CART}\n${body}\n` },
        price: { file: `${SC}/Price.scala` },
        name: { undefined: "def a: Int = missing", mismatch: 'def a: Int = "text"', argument: "def a: Int = total()", syntax: "def a(: Int = 1" },
        changed: SC_PRICE.replace("net: Int)", "net: Int, tax: Int)"),
        renamed: SC_PRICE.replace("total", "gross"),
        deleted: {},
        fee: { file: `${SC}/Fee.scala`, text: "package shop\n\ndef fee(net: Int, tax: Int): Int = net + tax\n", use: "def a: Int = fee(1)" },
        target: `${SC}/Cart.scala`,
        folder: SC,
        main: `${SC}/Main.scala`,
        brokenMain: 'package shop\n\n@main def run(): Unit =\n  Cart().add("x")\n',
      }),
      { name: "unknown import", files: { [`${SC}/Cart.scala`]: SC_CART.replace("package shop\n", "package shop\n\nimport nowhere.Thing\n") } },
    ],
    async compile(dir, env) {
      const done = await exec(this.tools["scala-cli"], ["compile", "--server=false", "--scala", "3.3.7", "-d", path.join(dir, "..", "scala-out"), path.join(dir, SC)], { cwd: path.dirname(dir), env });
      const found = [...`${done.stdout}${done.stderr}`.replaceAll(/\u001b\[[\d;]*m/g, "").matchAll(/(?:^\[error\] |-- .*?Error: )(.+?\.scala):\d+(?::\d+)?/gm)];
      return { rejected: done.code !== 0, errors: places(path.dirname(dir), found.map(([, file]) => ({ file }))).map(({ file, code }) => ({ file: file.replace(`${path.basename(dir)}/`, ""), code })) };
    },
  };

  // --- PowerShell and Bash ---
  const PS_CART = ". $PSScriptRoot/price.ps1\n\nfunction Get-Sum {\n    param([int[]] $Items)\n    $sum = 0\n    foreach ($item in $Items) { $sum += Get-Total $item }\n    return $sum\n}\n";
  const PS_PRICE = "function Get-Total {\n    param([int] $Net)\n    return $Net + [math]::Floor($Net / 5)\n}\n";
  const shell = find("pwsh") ?? find("powershell") ?? (windows ? path.join(process.env.SystemRoot, "System32/WindowsPowerShell/v1.0/powershell.exe") : null);
  const analyzer = findFile(path.join("PSScriptAnalyzer", "PSScriptAnalyzer.psd1")) ?? findFile(path.join("PSScriptAnalyzer", "1.25.0", "PSScriptAnalyzer.psd1"));
  const powershell = {
    tools: { powershell: shell, PSScriptAnalyzer: analyzer },
    warnings: true,
    noHook: true,
    base: { "cart.ps1": PS_CART, "price.ps1": PS_PRICE, "main.ps1": ". $PSScriptRoot/cart.ps1\n\nGet-Sum 100, 200\n" },
    target: "cart.ps1",
    hint: "\n# Nothing comes after this.\n",
    cases: [
      { name: "syntax error", files: { "cart.ps1": `${PS_CART}\nfunction Get-More {\n` } },
      { name: "missing end of a text", files: { "cart.ps1": `${PS_CART}\n$a = "text\n` } },
      { name: "unused variable", files: { "cart.ps1": `${PS_CART}\nfunction Get-More { $a = 1 }\n` } },
      { name: "alias of a command", files: { "cart.ps1": `${PS_CART}\ngci | Out-Null\n` } },
      { name: "syntax error, directory", files: { "price.ps1": `${PS_PRICE}}\n` }, target: ".", directory: true },
      { name: "syntax error at the start", files: { "main.ps1": ". $PSScriptRoot/cart.ps1\n\nGet-Sum (100\n" }, target: "main.ps1" },
    ],
    async compile(dir, env) {
      const script = `$ProgressPreference='SilentlyContinue'; Import-Module '${analyzer}'; Invoke-ScriptAnalyzer -Path '${dir}' -Recurse -Severity ParseError,Error,Warning | ForEach-Object { "$($_.ScriptPath)|$($_.RuleName)" }`;
      const done = await exec(shell, ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script], { cwd: dir, env });
      const found = [...done.stdout.matchAll(/^(.+?)\|(\w+)$/gm)];
      return { rejected: found.length > 0, errors: places(dir, found.map(([, file]) => ({ file }))) };
    },
  };

  const SH_CART = '#!/usr/bin/env bash\n# shellcheck source=price.sh\nsource "$(dirname "${BASH_SOURCE[0]}")/price.sh"\n\nsum() {\n  local all=0 item\n  for item in "$@"; do\n    all=$((all + $(total "$item")))\n  done\n  echo "$all"\n}\n';
  const bash = {
    tools: { bash: windows ? findFile("bash.exe") : find("bash"), shellcheck: find("shellcheck"), "bash-language-server": findCommand("bash-language-server")?.[0] },
    warnings: true,
    noHook: true,
    base: { "cart.sh": SH_CART, "price.sh": '#!/usr/bin/env bash\n\ntotal() {\n  echo $(($1 + $1 / 5))\n}\n', "main.sh": '#!/usr/bin/env bash\n# shellcheck source=cart.sh\nsource "$(dirname "$0")/cart.sh"\n\nsum 100 200\n' },
    target: "cart.sh",
    hint: "\n# Nothing comes after this.\n",
    cases: [
      { name: "unfinished condition", files: { "cart.sh": `${SH_CART}\nif true; then\n  echo 1\n` } },
      { name: "missing end of a text", files: { "cart.sh": `${SH_CART}\necho "text\n` } },
      { name: "variable without a value", files: { "cart.sh": `${SH_CART}\necho "$missing"\n` } },
      { name: "comparison that is none", files: { "cart.sh": `${SH_CART}\nif [ 1 = 1]; then echo 1; fi\n` } },
      { name: "syntax error, directory", files: { "price.sh": "#!/usr/bin/env bash\n\ntotal() {\n  echo 1\n" }, target: ".", directory: true },
      { name: "syntax error at the start", files: { "main.sh": '#!/usr/bin/env bash\nsource "$(dirname "$0")/cart.sh"\n\nsum $(\n' }, target: "main.sh" },
    ],
    async compile(dir, env) {
      const files = fs.readdirSync(dir).filter((name) => name.endsWith(".sh"));
      const done = await exec(this.tools.shellcheck, ["--norc", "-x", "-f", "gcc", "-S", "warning", ...files], { cwd: dir, env });
      const found = [...done.stdout.matchAll(/^(.+?\.sh):\d+:\d+: \w+: /gm)];
      return { rejected: done.code !== 0, errors: places(dir, found.map(([, file]) => ({ file }))) };
    },
  };

  // --- Ruby with Sorbet ---
  const RB_CART = "# typed: strict\n# frozen_string_literal: true\n\nrequire_relative 'price'\n\nclass Cart\n  extend T::Sig\n\n  sig { params(items: T::Array[Integer]).returns(Integer) }\n  def self.sum(items)\n    items.sum { |item| Price.total(item) }\n  end\nend\n";
  const RB_PRICE = "# typed: strict\n# frozen_string_literal: true\n\nclass Price\n  extend T::Sig\n\n  sig { params(net: Integer).returns(Integer) }\n  def self.total(net)\n    net + net / 5\n  end\nend\n";
  const sorbet = {
    tools: { srb: findFile("srb") },
    trusted: true,
    base: {
      "sorbet/config": "--dir\n.\n",
      "lib/cart.rb": RB_CART,
      "lib/price.rb": RB_PRICE,
      "main.rb": "# typed: true\n# frozen_string_literal: true\n\nrequire_relative 'lib/cart'\n\nputs Cart.sum([100])\n",
    },
    target: "lib/cart.rb",
    hint: "\n# Nothing comes after this.\n",
    cases: usual({
      cart: { file: "lib/cart.rb", with: (body) => `${RB_CART}\n${body}\n` },
      price: { file: "lib/price.rb" },
      name: { undefined: "puts Basket.new", mismatch: "puts Price.total('text')", argument: "puts Price.total", syntax: "def a(\nend" },
      changed: RB_PRICE.replace("net: Integer)", "net: Integer, tax: Integer)").replace("(net)", "(net, tax)"),
      renamed: RB_PRICE.replace("total", "gross"),
      deleted: {},
      fee: { file: "lib/fee.rb", text: "# typed: true\n\nclass Fee\n  def self.fee(net, tax)\n    net + tax\n  end\nend\n", use: "puts Fee.fee(1)" },
      target: "lib/cart.rb",
      folder: "lib",
      main: "main.rb",
      brokenMain: "# typed: true\n\nrequire_relative 'lib/cart'\n\nputs Cart.sum(['x'])\n",
    }),
    async compile(dir, env) {
      const done = await exec(this.tools.srb, ["tc", "--no-error-count"], { cwd: dir, env });
      const found = [...`${done.stdout}${done.stderr}`.matchAll(/^(\S+\.rb):\d+: .+ https:\/\/srb\.help\/(\d+)$/gm)];
      return { rejected: done.code !== 0, errors: places(dir, found.map(([, file]) => ({ file }))) };
    },
  };

  // --- Swift ---
  const SW_CART = "public struct Cart {\n    var items: [Int] = []\n\n    public init() {}\n\n    public mutating func add(_ item: Int) { items.append(item) }\n\n    public func sum() -> Int { items.map { total($0) }.reduce(0, +) }\n}\n";
  const SW_PRICE = "func total(_ net: Int) -> Int {\n    return net + net / 5\n}\n";
  const swift = {
    tools: { swift: find("swift") },
    trusted: true,
    base: {
      "Package.swift": '// swift-tools-version:5.9\nimport PackageDescription\n\nlet package = Package(\n    name: "Shop",\n    targets: [\n        .target(name: "Core"),\n        .executableTarget(name: "App", dependencies: ["Core"]),\n    ]\n)\n',
      "Sources/Core/Cart.swift": SW_CART,
      "Sources/Core/Price.swift": SW_PRICE,
      "Sources/App/main.swift": "import Core\n\nvar cart = Cart()\ncart.add(100)\nprint(cart.sum())\n",
    },
    target: "Sources/Core/Cart.swift",
    hint: "\n// Nothing comes after this.\n",
    cases: [
      ...usual({
        cart: { file: "Sources/Core/Cart.swift", with: (body) => `${SW_CART}\n${body}\n` },
        price: { file: "Sources/Core/Price.swift" },
        name: { undefined: "func a() -> Int { return missing }", mismatch: 'func a() -> Int { return "text" }', argument: "let a = total()", syntax: "func a( -> Int { return 1 }" },
        changed: SW_PRICE.replace("_ net: Int)", "_ net: Int, _ tax: Int)"),
        renamed: SW_PRICE.replace("total", "gross"),
        deleted: {},
        fee: { file: "Sources/Core/Fee.swift", text: "func fee(_ net: Int, _ tax: Int) -> Int { return net + tax }\n", use: "let a = fee(1)" },
        target: "Sources/Core/Cart.swift",
        folder: "Sources/Core",
        main: "Sources/App/main.swift",
        brokenMain: 'import Core\n\nvar cart = Cart()\ncart.add("x")\n',
      }),
      { name: "callee in other module, caller asked", files: { "Sources/Core/Cart.swift": SW_CART.replace("func add(_ item", "func add(item") }, target: "Sources/App/main.swift" },
    ],
    async compile(dir, env) {
      const build = () => exec(this.tools.swift, ["build", "--scratch-path", path.join(dir, "..", "swift-build")], { cwd: dir, env });
      let done = await build();
      // It gives up if a file was written at about the time when it starts.
      if (`${done.stdout}${done.stderr}`.includes("was modified during the build")) done = await build();
      const said = `${done.stdout}${done.stderr}`.replace(/\x1b\[[\d;]*m/g, "");
      const found = [...said.matchAll(/^(?:error: )?(\S.*?\.swift):\d+(?::\d+)?: (?:fatal )?(?:error: )?/gm)].filter(([line]) => line.includes("error: "));
      return { rejected: done.code !== 0, errors: places(dir, found.map(([, file]) => ({ file }))), said };
    },
  };

  // --- Gleam, which callwake only knows from the configuration ---
  const GLEAM_CART = "import gleam_price as price\n\npub fn sum(items: List(Int)) -> Int {\n  case items {\n    [] -> 0\n    [item, ..rest] -> price.total(item) + sum(rest)\n  }\n}\n";
  const GLEAM_PRICE = "pub fn total(net: Int) -> Int {\n  net + net / 5\n}\n";
  const gleam = {
    tools: { gleam: find("gleam"), erl: find("erl") },
    trusted: true,
    config: '\n[languages.gleam]\nextensions = ["gleam"]\ncommand = ["gleam", "lsp"]\nmanifests = ["gleam.toml"]\nline_comment = "//"\nreports_before_answers = true\n',
    base: {
      "gleam.toml": 'name = "shop"\nversion = "1.0.0"\n',
      "src/cart.gleam": GLEAM_CART,
      "src/gleam_price.gleam": GLEAM_PRICE,
      "src/shop.gleam": "import cart\n\npub fn main() {\n  cart.sum([100])\n}\n",
    },
    target: "src/cart.gleam",
    hint: "\n// Nothing comes after this.\n",
    cases: usual({
      cart: { file: "src/cart.gleam", with: (body) => `${GLEAM_CART}\n${body}\n` },
      price: { file: "src/gleam_price.gleam" },
      name: { undefined: "pub fn a() -> Int {\n  missing\n}", mismatch: 'pub fn a() -> Int {\n  "text"\n}', argument: "pub fn a() -> Int {\n  price.total()\n}", syntax: "pub fn a( -> Int {\n  1\n}" },
      changed: GLEAM_PRICE.replace("net: Int)", "net: Int, tax: Int)"),
      renamed: GLEAM_PRICE.replace("total", "gross"),
      deleted: {},
      target: "src/cart.gleam",
      folder: "src",
      main: "src/shop.gleam",
      brokenMain: 'import cart\n\npub fn main() {\n  cart.sum(["x"])\n}\n',
      config: { "gleam.toml": 'name = "shop\n' },
    }),
    async compile(dir, env) {
      const done = await exec(this.tools.gleam, ["check"], { cwd: dir, env });
      const found = [...`${done.stdout}${done.stderr}`.matchAll(/┌─ (.+?\.gleam):\d+:\d+/g)];
      return { rejected: done.code !== 0, errors: places(dir, found.map(([, file]) => ({ file }))) };
    },
  };

  return { dart, php, lua, luau, elixir, vue, svelte, zig, scala, powershell, bash, sorbet, swift, gleam };
}
