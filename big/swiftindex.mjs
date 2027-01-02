// When sourcekit-lsp knows all uses, and when it is back after a crash of the compiler.
import { Server, sleep, short } from "./lsp.mjs";
import fs from "node:fs";
import path from "node:path";
import { execSync } from "node:child_process";
const cwd = fs.realpathSync(process.argv[2]), command = process.argv[3], name = process.argv[4];
const variants = {
  none: { options: {} }, background: { options: { backgroundIndexing: true } },
  ours: { options: { backgroundIndexing: true, experimentalFeatures: ["sourcekit-options-request"] } },
  argument: { options: {}, args: ["--experimental-feature", "background-indexing"] },
};
const { options, args = [] } = variants[name];
fs.rmSync(path.join(cwd, ".build/index-build"), { recursive: true, force: true, maxRetries: 5 });
const s = new Server({ command, args, cwd, options, ignore: ["workDoneProgress/create", "registerCapability", "-> open", "$/progress", "window/logMessage", "initialized", "diagnostic/refresh"], capabilities: { textDocument: { diagnostic: { dynamicRegistration: true } }, window: { workDoneProgress: true } } });
console.log(`\n===== ${name}`);
await s.initialize();
const money = "Sources/Shop/Core/Money.swift", test = "Tests/ShopTests/MoneyTests.swift", f35 = "Sources/Shop/Features/F3/Feature035.swift";
s.open(money, "swift"); s.open(test, "swift");
const sync = async () => { for (const [m, p] of [["workspace/synchronize", { index: true }], ["workspace/_pollIndex", {}]]) { const r = await s.request(m, p).then(() => "ok", (e) => e.message); if (r === "ok") return `${m} ${s.lastMs} ms`; } return "none"; };
const uses = async () => { const r = await s.request("textDocument/references", { textDocument: { uri: s.uri(money) }, position: { line: 1, character: 5 }, context: { includeDeclaration: false } }).catch((e) => e.message); return Array.isArray(r) ? r.length : r; };
let last = "";
const look = async () => {
  const waited = await sync(); const count = await uses(); const symbols = await s.request("workspace/symbol", { query: "run03" }).then((r) => r?.length, (e) => e.message);
  const pulled = await s.request("textDocument/diagnostic", { textDocument: { uri: s.uri(test) } }).then((r) => r.items?.map((i) => i.message).join("; "), (e) => e.message);
  const line = `uses ${count}, symbols ${symbols}, test file: ${short(pulled || "clean")}`;
  if (line !== last) s.say("=>", `${waited}: ${line}`); last = line; return count;
};
for (let i = 0; i < 60; i++) { const n = await look(); if (n >= 103 && i > 2) break; await sleep(500); }
s.say("=>", `last: ${last}`);
if (process.platform === "darwin" && name === "ours") {
  for (const pause of [1000, 14000]) {
    const hover = () => s.request("textDocument/hover", { textDocument: { uri: s.uri(money) }, position: { line: 1, character: 6 } }).then((r) => (r ? "answer" : "null"), (e) => e.message);
    const first = () => s.request("textDocument/hover", { textDocument: { uri: s.uri(money) }, position: { line: 0, character: 0 } }).then((r) => (r ? "answer" : "null"), (e) => e.message);
    console.log(`killed, asked every ${pause} ms`); try { execSync("pkill -9 -f SourceKitService"); } catch { console.log("nothing to kill"); }
    for (let at = 0; at < 30000; at += pause) { s.say("=>", `hover ${await hover()}, at the start ${await first()}, pulled ${await s.request("textDocument/diagnostic", { textDocument: { uri: s.uri(money) } }).then((r) => r.items?.length, (e) => e.message)}`); await sleep(pause); }
  }
}
await s.stop(); process.exit(0);
