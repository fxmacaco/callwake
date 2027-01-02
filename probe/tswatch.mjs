// tswatch.mjs <work dir> <server command>: how long tsserver needs to notice created and deleted files
import fs from "node:fs"; import path from "node:path"; import { Server, project, sleep } from "./lsp.mjs";
const [work, command, ...args] = process.argv.slice(2);
const money = "export function total(net: number): number {\n  return net * 2;\n}\n";
const base = { "tsconfig.json": '{ "compilerOptions": { "strict": true, "noEmit": true, "module": "esnext", "moduleResolution": "bundler" }, "include": ["src"] }\n', "package.json": '{ "name": "a", "type": "module" }\n', "src/core/money.ts": money, "src/app/a.ts": 'import { total } from "../core/money";\nexport const x: number = total(1);\n', "src/app/b.ts": "export const y = 1;\n" };
const req = (s, name, a, ...more) => s.request("workspace/executeCommand", { command: "typescript.tsserverRequest", arguments: [name, a, ...more] }, 8000);
const only = process.env.ONLY;
async function run(name, { before = async () => {}, after = async () => {}, settings = {}, options = {}, config } = {}) {
  if (only && !name.includes(only)) return;
  const dir = project(path.join(work, name.replace(/\W+/g, "-")), { ...base, ...(config && { "tsconfig.json": config }) });
  const s = new Server({ command, args, cwd: dir, settings, options, quiet: !process.env.V });
  const file = (f) => path.join(dir, f).replaceAll("\\", "/");
  const until = async (count) => { const at = Date.now(); let n; for (;;) { const r = await req(s, "semanticDiagnosticsSync", { file: file("src/app/a.ts") }); n = (r.body ?? []).length; if (n === count || Date.now() - at > 6000) return `${n === count ? "" : "NEVER "}${Date.now() - at} ms`; await sleep(20); } };
  const line = [];
  try {
    await s.initialize(); await before(s, file, dir); s.open("src/app/a.ts", "typescript"); line.push(`start ${await until(0)}`); await sleep(1500);
    for (let i = 0; i < 3; i++) {
      fs.rmSync(path.join(dir, "src/core/money.ts")); s.watched([["src/core/money.ts", 3]]); line.push(`gone ${await until(1)}`);
      if (i === 2) await sleep(3000);
      fs.writeFileSync(path.join(dir, "src/core/money.ts"), money); s.watched([["src/core/money.ts", 1]]); await after(s, file, "src/core/money.ts"); line.push(`back ${await until(0)}`);
    }
    s.change("src/app/a.ts", 'import { fee } from "../tax/fee";\nexport const x: number = fee(1);\n'); line.push(`missing ${await until(1)}`); await sleep(200);
    fs.mkdirSync(path.join(dir, "src/tax")); fs.writeFileSync(path.join(dir, "src/tax/fee.ts"), "export const fee = (n: number): number => n;\n"); s.watched([["src/tax/fee.ts", 1]]); await after(s, file, "src/tax/fee.ts"); line.push(`new directory ${await until(0)}`);
  } catch (e) { line.push(`FAILED ${e.message}`); }
  console.log(`${name}: ${line.join(", ")}`); await s.stop();
}
const openClose = async (s, file, name) => { s.open(name, "typescript"); s.close(name); };
const sync = { watchOptions: { synchronousWatchDirectory: true } };
await run("as it is");
await run("open and close", { after: openClose });
await run("reloadProjects", { after: async (s) => { await req(s, "reloadProjects", undefined, { expectsResult: false }).catch((e) => { throw new Error(`reloadProjects: ${e.message}`); }); } });
await run("sync by configure", { before: async (s) => { await req(s, "configure", sync); } });
await run("sync by setting", { settings: { typescript: { tsserver: sync }, javascript: {}, vtsls: {} } });
await run("sync and open", { before: async (s) => { await req(s, "configure", sync); }, after: openClose });
await run("projectInfo", { after: async (s, file) => { await req(s, "projectInfo", { file: file("src/app/a.ts"), needFileNameList: false }); } });
process.exit(0);
