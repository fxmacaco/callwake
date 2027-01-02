// A small LSP client that behaves like callwake's, and prints a timeline.
import { spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL, fileURLToPath } from "node:url";

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const SEV = { 1: "E", 2: "W", 3: "I", 4: "H" };
export const short = (v, n = 220) => { const s = typeof v === "string" ? v : JSON.stringify(v); return s === undefined ? "undefined" : s.length > n ? s.slice(0, n) + `…(${s.length})` : s; };
// Like callwake: normalized drive, no escaping of the colon.
// URI=vscode writes them like VS Code: a small drive letter and an escaped colon.
export const uriOf = (file) => { const href = pathToFileURL(file).href; return process.env.URI === "vscode" ? href.replace(/^file:\/\/\/([A-Za-z]):/, (_, d) => `file:///${d.toLowerCase()}%3A`) : process.env.URI === "small" ? href.replace(/^file:\/\/\/([A-Za-z]):/, (_, d) => `file:///${d.toLowerCase()}:`) : href; };

/** The end of a text, as a position. */
const endOf = (text) => { const lines = text.split(/\r\n|\n|\r/); return { line: lines.length - 1, character: lines.at(-1).length }; };
export class Server {
  constructor({ command, args = [], cwd, env = {}, settings = {}, options = {}, quiet = false, capabilities = {}, log = console.log, ignore = [], onRequest = {}, trace = false }) {
    Object.assign(this, { cwd, settings, options, quiet, extra: capabilities, log, ignore, onRequest, trace });
    this.start = Date.now();
    this.pending = new Map();
    this.id = 1;
    this.diags = new Map();
    this.pushes = [];
    this.notes = [];
    this.child = spawn(command, args, { cwd, env: { ...process.env, ...env }, stdio: ["pipe", "pipe", "pipe"], windowsHide: true });
    this.buffer = Buffer.alloc(0);
    this.child.stdout.on("data", (chunk) => this.read(chunk));
    this.child.stderr.setEncoding("utf8").on("data", (text) => { for (const line of text.split(/\r?\n/)) if (line.trim()) this.say("stderr", short(line, 300)); });
    this.child.on("exit", (code, signal) => { this.exited = true; this.say("EXIT", `code ${code} ${signal ?? ""}`); for (const p of this.pending.values()) p.reject(new Error("exited")); });
    this.child.on("error", (err) => this.say("ERROR", String(err)));
    this.child.stdin.on("error", () => {});
  }
  t() { return String(Date.now() - this.start).padStart(6); }
  say(what, text = "") { if (!this.quiet && !this.ignore.some((i) => what.includes(i))) this.log(`${this.t()} ${what} ${text}`); }
  read(chunk) {
    this.buffer = Buffer.concat([this.buffer, chunk]);
    for (;;) {
      const end = this.buffer.indexOf("\r\n\r\n");
      if (end < 0) return;
      const length = Number(/content-length:\s*(\d+)/i.exec(this.buffer.subarray(0, end).toString())?.[1]);
      if (this.buffer.length < end + 4 + length) return;
      const body = this.buffer.subarray(end + 4, end + 4 + length).toString("utf8");
      this.buffer = this.buffer.subarray(end + 4 + length);
      this.on(JSON.parse(body));
    }
  }
  write(message) {
    const body = Buffer.from(JSON.stringify({ jsonrpc: "2.0", ...message }));
    this.child.stdin.write(`Content-Length: ${body.length}\r\n\r\n`);
    this.child.stdin.write(body);
  }
  section(name) { return name ? name.split(".").reduce((node, key) => node?.[key], this.settings) ?? null : this.settings; }
  on(message) {
    const { id, method, params } = message;
    if (method && id !== undefined) {
      let result = null;
      if (this.onRequest[method]) result = this.onRequest[method](params);
      else if (method === "workspace/configuration") result = params.items.map((item) => this.section(item.section));
      else if (method === "workspace/workspaceFolders") result = [{ uri: uriOf(this.cwd), name: path.basename(this.cwd) }];
      else if (method === "workspace/applyEdit") result = { applied: false };
      this.say(`<-? ${method}`, short(params));
      this.write({ id, result });
      return;
    }
    if (method) {
      if (method === "textDocument/publishDiagnostics") { (this.reports ??= new Map()).set(params.uri, params.diagnostics);
        const file = params.uri.startsWith("file:") ? path.relative(this.cwd, fileURLToPath(params.uri)).replaceAll("\\", "/") : params.uri;
        this.diags.set(file, params.diagnostics);
        this.pushes.push({ at: Date.now() - this.start, file, version: params.version, count: params.diagnostics.length });
        this.say("<- diagnostics", `${file} v${params.version ?? "-"} ${params.diagnostics.length}: ${params.diagnostics.slice(0, 6).map((d) => `${SEV[d.severity] ?? "?"}${d.range.start.line + 1}:${d.range.start.character + 1} ${short(d.code ?? "", 40)} ${short(d.message, 90)}`).join(" | ")}`);
      } else {
        this.notes.push({ at: Date.now() - this.start, method, params });
        this.say(`<- ${method}`, short(params));
      }
      return;
    }
    const waiting = this.pending.get(id);
    if (!waiting) return;
    this.pending.delete(id);
    if (message.error) waiting.reject(Object.assign(new Error(message.error.message), { code: message.error.code }));
    else waiting.resolve(message.result);
  }
  request(method, params, limit = 60000) {
    const id = this.id++;
    const sent = Date.now();
    this.write({ id, method, params });
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => { this.pending.delete(id); reject(new Error(`timeout ${method}`)); }, limit);
      const done = (f) => (v) => { clearTimeout(timer); this.lastMs = Date.now() - sent; f(v); };
      this.pending.set(id, { resolve: done(resolve), reject: done(reject) });
    });
  }
  async ask(method, params, n = 400) {
    try { const r = await this.request(method, params); this.say(`=> ${method} (${this.lastMs} ms)`, short(r, n)); return r; }
    catch (e) { this.say(`=> ${method} FAILED`, `${e.code ?? ""} ${short(e.message, 300)}`); return undefined; }
  }
  notify(method, params) { this.write({ method, params }); }
  async initialize() {
    const result = await this.request("initialize", {
      processId: process.pid, clientInfo: { name: "callwake", version: "1.3.0" }, rootUri: uriOf(this.cwd),
      workspaceFolders: [{ uri: uriOf(this.cwd), name: path.basename(this.cwd) }], initializationOptions: this.options,
      capabilities: {
        window: { workDoneProgress: true },
        workspace: { configuration: true, workspaceFolders: true, didChangeWatchedFiles: { dynamicRegistration: true }, diagnostics: { refreshSupport: true }, workspaceEdit: { documentChanges: true, resourceOperations: ["create", "rename", "delete"] }, fileOperations: { willRename: true }, ...this.extra.workspace },
        textDocument: { synchronization: { didSave: true, dynamicRegistration: false }, publishDiagnostics: { relatedInformation: true, versionSupport: true }, diagnostic: { dynamicRegistration: false }, hover: { contentFormat: ["markdown", "plaintext"] }, definition: { linkSupport: true }, references: {}, rename: {}, codeAction: { codeActionLiteralSupport: { codeActionKind: { valueSet: ["quickfix", "source", "source.organizeImports"] } } }, documentSymbol: { hierarchicalDocumentSymbolSupport: true }, ...this.extra.textDocument },
        experimental: { serverStatusNotification: true, ...this.extra.experimental },
      },
    });
    this.caps = result.capabilities;
    this.say("initialized", short({ server: result.serverInfo, caps: result.capabilities }, 3000));
    this.notify("initialized", {});
    return result;
  }
  uri(file) { return uriOf(path.join(this.cwd, file)); }
  open(file, languageId, text = fs.readFileSync(path.join(this.cwd, file), "utf8")) {
    this.versions ??= {}; this.versions[file] = 1; this.texts ??= {}; this.texts[file] = text;
    this.say("-> open", file);
    this.notify("textDocument/didOpen", { textDocument: { uri: this.uri(file), languageId, version: 1, text } });
  }
  /** Writes the file and tells the server like callwake does. */
  change(file, text, { disk = true, save = true, watched = true } = {}) {
    if (disk) { fs.mkdirSync(path.dirname(path.join(this.cwd, file)), { recursive: true }); fs.writeFileSync(path.join(this.cwd, file), text); }
    if (watched) this.notify("workspace/didChangeWatchedFiles", { changes: [{ uri: this.uri(file), type: 2 }] });
    if (this.versions?.[file]) {
      const version = ++this.versions[file];
      this.say("-> change", `${file} v${version}`);
      this.notify("textDocument/didChange", { textDocument: { uri: this.uri(file), version }, contentChanges: [this.caps?.textDocumentSync?.change === 2 && !process.env.NORANGE ? { range: { start: { line: 0, character: 0 }, end: endOf(this.texts[file]) }, text } : { text }] }); this.texts[file] = text;
      if (save && this.caps?.textDocumentSync?.save) this.notify("textDocument/didSave", { textDocument: { uri: this.uri(file) }, ...(this.caps.textDocumentSync.save.includeText ? { text } : {}) });
    } else this.say("-> changed on disk", file);
  }
  /** Asks for the errors like callwake does, and shows how long the answer took. */
  async pull(file) { const r = await this.request("textDocument/diagnostic", { textDocument: { uri: this.uri(file) } }, 30000).catch((e) => ({ error: e.message })); this.say(`=> pull ${file} (${this.lastMs} ms)`, r.error ? "FAILED " + r.error : `${r.kind} ${(r.items ?? []).length}: ${(r.items ?? []).slice(0, 8).map((d) => `${SEV[d.severity] ?? "?"}${d.range.start.line + 1}:${d.range.start.character + 1} ${short(d.code ?? "", 40)} ${short(d.message, 90)}`).join(" | ")}`); return r.items; }
  close(file) { delete this.versions[file]; this.notify("textDocument/didClose", { textDocument: { uri: this.uri(file) } }); this.say("-> close", file); }
  watched(list) { this.say("-> watched", short(list)); this.notify("workspace/didChangeWatchedFiles", { changes: list.map(([file, type]) => ({ uri: this.uri(file), type })) }); }
  async barrier() { const at = Date.now(); try { await this.request("$/callwake/barrier", undefined, 2000); this.say("barrier", `answered after ${Date.now() - at} ms`); } catch (e) { this.say("barrier", `${e.code ?? ""} ${short(e.message, 80)} after ${Date.now() - at} ms`); } }
  pos(file, needle, offset = 0, nth = 0) {
    const text = fs.readFileSync(path.join(this.cwd, file), "utf8");
    let at = -1; for (let i = 0; i <= nth; i++) at = text.indexOf(needle, at + 1);
    if (at < 0) throw new Error(`${needle} not in ${file}`);
    const before = text.slice(0, at + offset).split("\n");
    return { line: before.length - 1, character: before.at(-1).length };
  }
  at(file, needle, offset, nth) { return { textDocument: { uri: this.uri(file) }, position: this.pos(file, needle, offset, nth) }; }
  /** Waits until nothing has arrived for `quiet` ms. */
  async settle(quiet = 1500, limit = 60000) {
    const end = Date.now() + limit;
    let count = -1;
    while (Date.now() < end && !this.exited) { const now = this.pushes.length + this.notes.length; if (now === count) return; count = now; await sleep(quiet); }
  }
  async stop() {
    if (this.exited) return;
    try { await this.request("shutdown", undefined, 3000); } catch {}
    this.notify("exit"); await sleep(300); if (!this.exited) { this.child.kill(); await sleep(200); }
  }
}
export function project(dir, files) {
  fs.rmSync(dir, { recursive: true, force: true });
  for (const [name, text] of Object.entries(files)) { const p = path.join(dir, name); fs.mkdirSync(path.dirname(p), { recursive: true }); fs.writeFileSync(p, text); }
  return fs.realpathSync.native(dir);
}
