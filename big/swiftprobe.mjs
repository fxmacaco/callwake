// What sourcekit-lsp says and when, on the big project.
import { Server, sleep } from "./lsp.mjs";
import fs from "node:fs";
import path from "node:path";
import { execSync } from "node:child_process";
const cwd = fs.realpathSync(process.argv[2]), command = process.argv[3], dynamic = process.argv[4] === "dynamic";
const s = new Server({ command, cwd, ignore: ["$/progress", "window/workDoneProgress/create", "window/logMessage"], capabilities: { textDocument: { diagnostic: { dynamicRegistration: dynamic } } },
  options: { backgroundIndexing: true, swiftPublishDiagnosticsDebounceDuration: 0, experimentalFeatures: ["sourcekit-options-request"] } });
const feature = (i) => `Sources/Shop/Features/F${Math.floor(i / 10)}/Feature${String(i).padStart(3, "0")}.swift`;
const read = (f) => fs.readFileSync(path.join(cwd, f), "utf8");
const sync = async () => { for (const [m, p] of [["workspace/synchronize", { index: true }], ["workspace/_pollIndex", {}]]) { const r = await s.ask(m, p); if (r !== undefined) return; } };
const options = async (f) => { const r = await s.request("workspace/_sourceKitOptions", { textDocument: { uri: s.uri(f) }, prepareTarget: false, allowFallbackSettings: true }).catch((e) => ({ error: e.message })); s.say(`=> options ${f} (${s.lastMs} ms)`, JSON.stringify({ kind: r.kind, error: r.error, args: r.compilerArguments?.length, prepared: r.didPrepareTarget })); };
const f35 = feature(35), f36 = feature(36), money = "Sources/Shop/Core/Money.swift";
const title = (t) => console.log(`\n### ${t}`);
await s.initialize();
title("first answers, before the index");
s.open(f35, "swift"); await s.pull(f35); await options(f35); await sync(); await options(f35); await s.pull(f35);
title("hover at the start"); await s.ask("textDocument/hover", { textDocument: { uri: s.uri(f35) }, position: { line: 0, character: 0 } });
title("an error, pulled at once"); const good = read(f35);
s.change(f35, good.replace("(amount + 35)", '("x")')); await s.pull(f35); await sleep(1500);
title("fixed, pulled at once"); s.change(f35, good); await s.pull(f35); await sleep(1500);
title("an error, only waiting for reports"); s.change(f35, good.replace("doubled(35)", "missing(35)")); await sleep(2500); s.change(f35, good); await sleep(2500);
title("the callee changes");
s.open(money, "swift"); await s.pull(money); const was = read(money); s.change(money, was.replace("(_ net: Int)", "(_ net: Int, _ rate: Int)"));
await s.pull(f35); await sync(); await s.pull(f35); await sleep(2000); await s.pull(f35);
title("and back"); s.change(money, was); await s.pull(f35); await sync(); await s.pull(f35); await sleep(1000);
title("the callee changes, closed, only on disk"); s.close(money); s.change(money, was.replace("(_ net: Int)", "(_ net: Int, _ rate: Int)")); await s.pull(f35); await sync(); await s.pull(f35);
title("and back"); s.change(money, was); await sync(); await s.pull(f35);
title("forty files at once"); let at = Date.now();
for (let i = 40; i < 80; i++) s.open(feature(i), "swift");
const quiet = s.quiet; s.quiet = true; await Promise.all([...Array(40).keys()].map((i) => s.pull(feature(40 + i)))); s.quiet = quiet; console.log(`${Date.now() - at} ms for 40 pulls`);
at = Date.now(); await s.pull(feature(41)); await s.pull(feature(79));
title("a file outside of all targets"); fs.mkdirSync(path.join(cwd, "scripts"), { recursive: true }); fs.writeFileSync(path.join(cwd, "scripts/tool.swift"), "let a: Int = \"x\"\nmissing()\n");
s.watched([["scripts/tool.swift", 1]]); s.open("scripts/tool.swift", "swift"); await options("scripts/tool.swift"); await s.pull("scripts/tool.swift");
title("the manifest"); s.open("Package.swift", "swift"); await options("Package.swift"); await s.pull("Package.swift");
const manifest = read("Package.swift"); s.change("Package.swift", manifest.replace('name: "Shop",', 'nam: "Shop",'), { disk: false }); await s.pull("Package.swift"); s.change("Package.swift", manifest, { disk: false });
title("a new file"); const added = "Sources/Shop/Core/Extra.swift"; fs.writeFileSync(path.join(cwd, added), "func extra(_ a: Int) -> Int {\n    return addTax(a)\n}\n");
s.open(added, "swift"); await options(added); await s.pull(added); s.watched([[added, 1]]); await options(added); await s.pull(added); await sync(); await options(added); await s.pull(added);
title("it is used"); s.change(f36, read(f36).replace("doubled(36)", "extra(36)")); await s.pull(f36); s.open(f36, "swift"); await s.pull(f36);
title("it is removed"); s.close(added); fs.rmSync(path.join(cwd, added)); s.watched([[added, 3]]); await s.pull(f36); await sync(); await s.pull(f36);
title("a test"); const test = "Tests/ShopTests/MoneyTests.swift"; s.open(test, "swift"); await options(test); await s.pull(test);
s.change(money, was.replace("(_ net: Int)", "(_ net: Int, _ rate: Int)")); await s.pull(test); await sync(); await s.pull(test); s.change(money, was); await sync(); await s.pull(test);
if (process.platform === "darwin") {
  title("the service is killed"); const kill = () => { try { execSync("pkill -9 -f SourceKitService"); return "killed"; } catch { return "nothing to kill"; } };
  s.ignore = []; s.change(f35, good.replace("(amount + 35)", '("x")')); await s.pull(f35); console.log(kill()); await s.pull(f35); await s.ask("textDocument/hover", { textDocument: { uri: s.uri(f35) }, position: { line: 0, character: 0 } }); await sleep(500); await s.pull(f35); await sleep(6000); await s.pull(f35); await sleep(6000); await s.pull(f35); await s.ask("textDocument/hover", { textDocument: { uri: s.uri(f35) }, position: { line: 2, character: 16 } });
}
await s.stop(); process.exit(0);
