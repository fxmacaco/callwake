"""Runs every command of callwake on a generated project, and compares the answers with what is known about it."""
import json, os, re, subprocess, sys, time
BIG = os.environ.get("BIG") 
BIN = os.environ.get("CWBIN") or f"{BIG}/../bin/callwake.exe"
verbose = "-v" in sys.argv
sys.stdout.reconfigure(line_buffering=True, encoding='utf-8')
names = [a for a in sys.argv[1:] if not a.startswith("-")]
only = [a[7:] for a in sys.argv if a.startswith("--only=")]


# The files that describe a project, and what makes them unreadable if it is put at their start.
CONFIGS = [(r"(ts|js)config\.json", "{{"), (r"composer\.json", "{{"), (r"\.luarc\.json", "{{"), (r"\.luaurc", "{{"), (r"pubspec\.yaml", "a: [\n"), (r"analysis_options\.yaml", "a: [\n"),
    (r"mix\.exs", "defmodule ( do\n"), (r"build\.zig", "const x = ;\n"), (r"build\.sbt", "val x = (\n"), (r"Gemfile", "gem (((\n"), (r"gleam\.toml", "[[[\n"), (r"pyproject\.toml", "[[[\n"),
    (r"pyrightconfig\.json", "{{"), (r"go\.mod", "modul x y z\n"), (r"Cargo\.toml", "[[[\n"), (r"(settings|build)\.gradle(\.kts)?", "val x = (((\n"), (r".*\.csproj", "<<<"), (r".*\.slnx", "<<<"),
    (r"compile_commands\.json", "{{"), (r"compile_flags\.txt", "-std=c++99999\n-include missing_header.h\n"), (r"Package\.swift", "let x = (((\n"), (r"\.shellcheckrc", "nonsense here\n"), (r"sorbet/config", "--nonsense-option\n")]


class Run:
    def __init__(self, code, out, err, ms):
        self.code, self.out, self.err, self.ms = code, out, err, ms
        try: self.json = json.loads(out)
        except ValueError: self.json = None
    def __getitem__(self, key): return (self.json or {}).get(key)
    def brief(self):
        text = json.dumps(self.json, ensure_ascii=False) if self.json is not None else self.out.strip()
        text = re.sub(r'"uri": "[^"]*", |"origin_uri": "[^"]*", ', "", text)
        return f"exit {self.code}: {text if len(text) < 900 else text[:450] + ' ... ' + text[-400:]} {self.err.strip()[-400:]}"


class Tester:
    def __init__(self, name):
        self.m = json.load(open(f"{BIG}/{name}.json"))
        self.name, self.dir = name, f"{BIG}/{name}"
        self.failed, self.passed, self.notes = [], 0, []
        self.env = dict(os.environ)

    def cw(self, *args, as_json=True, stdin=None):
        at = time.time()
        done = subprocess.run([BIN, *args, *(["--json"] if as_json else [])], cwd=self.dir, env=self.env, capture_output=True, text=True, encoding="utf-8", input=stdin)
        return Run(done.returncode, done.stdout, done.stderr, int((time.time() - at) * 1000))
    def git(self, *args): return subprocess.run(["git", *args], cwd=self.dir, capture_output=True, text=True, encoding="utf-8").stdout
    def is_clean(self): return self.git("status", "--porcelain") == ""
    def read(self, path): return open(f"{self.dir}/{path}", encoding="utf-8", newline="").read()
    def write(self, path, text):
        os.makedirs(os.path.dirname(f"{self.dir}/{path}"), exist_ok=True)
        with open(f"{self.dir}/{path}", "w", encoding="utf-8", newline="") as f: f.write(text)
    def sources(self):
        listed = self.git("ls-files", "-co", "--exclude-standard").split("\n")
        return [p for p in listed if p and os.path.isfile(f"{self.dir}/{p}") and p.rsplit(".", 1)[-1] in self.m["extensions"]]
    def count(self, word, files=None):
        pattern = re.compile(rf"(?<![\w$]){re.escape(word)}(?![\w])")
        comment = self.m.get("comment", "//").strip()
        def lines(p): return [l for l in self.read(p).split("\n") if not l.strip().startswith((comment, "/**", "* "))]
        return sum(len(pattern.findall(l)) for p in (files or self.sources()) for l in lines(p))

    def step(self, name, run, ok, detail=""):
        ms = f"{run.ms:6d} ms" if run else " " * 9
        if ok:
            self.passed += 1
            if verbose: print(f"  ok   {ms}  {name}")
            return True
        self.failed.append(name)
        print(f"  FAIL {ms}  {name}  {detail}\n         {run.brief() if run else ''}")
        try: new = run["new_errors"] if run else None
        except Exception: new = None
        if new: print(f"         {run['status']} {run['reason']}: {len(new)} new errors: " + "; ".join(f"{d.get('uri', '?').rsplit('/', 1)[-1]}:{d['range']['start']['line']}:{d['range']['start']['character']} {d['message'][:60]}" for d in new[:12]))
        return False
    def note(self, text): self.notes.append(text); print(f"  note            {text}")
    def wants(self, part): return not only or any(o in part for o in only)
    def expected(self, command): return self.m.get("expect", {}).get(command)

    def errors(self, run, severity=None): return [d for d in run["diagnostics"] or [] if not severity or d["severity"] == severity]
    def complete(self, run): return run["status"] == "complete"

    def check_part(self):
        m = self.m
        r = self.cw("check", ".")
        if r["status"] == "partial" and m.get("warms_up"): self.note(f"first check: {r['reason']} ({r.ms} ms)"); r = self.cw("check", ".")
        self.step("check ., everything clean", r, self.complete(r) and not r["total_count"] and r["scope"]["files_checked"] == m["sources"], f"expected {m['sources']} files")
        r = self.cw("check", m["features"][35]); self.step("check one file", r, self.complete(r) and not r["total_count"])
        f35 = m["features"][35]; text = self.read(f35)
        cases = {key: m.get(key) for key in ["wrong", "unknown", "syntax"]} | m.get("cases", {})
        for key, case in cases.items():
            if not case: self.note(f"no case '{key}'"); continue
            old, new, message = case
            assert old == "" or old in text, (key, old)
            self.write(f35, text + new if old == "" else text.replace(old, new, 1))
            r = self.cw("check", f35)
            found = [d for d in self.errors(r) if re.search(message, d["message"])]
            wrong_line = (text if old == "" else text[:text.index(old)]).count("\n") + 1
            self.step(f"{key}: the file itself", r, len(found) > 0 and r.code == 0, f"expected {message!r} near line {wrong_line}")
            if found and old and abs(found[0]["range"]["start"]["line"] + 1 - wrong_line) > 3: self.step(f"{key}: line", r, False, f"expected line {wrong_line}")
            r = self.cw("check", "."); found = [d for d in self.errors(r) if re.search(message, d["message"])]
            self.step(f"{key}: the directory", r, len(found) > 0 and all(f35 in d["uri"] for d in found[:1]))
            r = self.cw("check", m["money"]); self.step(f"{key}: another file is not blamed", r, r["status"] in ("complete", "partial") and not r["total_count"])
            self.write(f35, text)
            r = self.cw("check", f35); self.step(f"{key}: clean again", r, self.complete(r) and not r["total_count"])
        self.forget_part(f35, text, cases.get("wrong") or cases.get("unknown") or cases.get("syntax"))
        if "signature" in m:
            old, new, message, files = m["signature"]; money = self.read(m["money"]); assert old in money
            self.write(m["money"], money.replace(old, new, 1))
            r = self.cw("check", "--dependents", m["money"])
            self.step("callee changed: --dependents", r, (r["total_count"] or 0) >= files and re.search(message, json.dumps(r["diagnostics"])) is not None, f"expected at least {files} errors")
            r = self.cw("check", f35); self.step("callee changed: a caller", r, (r["total_count"] or 0) > 0 or (m.get("stops_early") and r["status"] == "partial"))
            r = self.cw("check", m["money"]); self.step("callee changed: the callee itself", r, r["status"] in ("complete", "partial") and not [d for d in r["diagnostics"] or [] if d["severity"] == "error"])
            self.write(m["money"], money)
            r = self.cw("check", "--dependents", m["money"]); self.step("callee restored: --dependents", r, self.complete(r) and not r["total_count"])
        if "fix" in m: self.fix_part()
        else: self.note("no case 'fix'")

    def forget_part(self, f35, text, case):
        """Only so many documents stay open. An error must not be forgotten when its file is closed."""
        if not case: return
        old, new, message = case
        self.write(f35, text + new if old == "" else text.replace(old, new, 1))
        self.cw("check", f35)
        files = [p for p in self.sources() if p != f35]; dirs = {os.path.dirname(p) for p in files}
        whole = [d for d in dirs if d and not any(o.startswith(d + "/") for o in dirs) and not f35.startswith(d + "/")]
        at = time.time()
        for path in whole + [p for p in files if os.path.dirname(p) not in whole]: self.cw("check", path)
        r = self.cw("check", f35)
        self.step(f"still known after {len(files)} other files ({time.time() - at:.0f} s)", r, any(re.search(message, d["message"]) for d in self.errors(r)))
        self.write(f35, text)
        r = self.cw("check", f35); self.step("clean again after that", r, self.complete(r) and not r["total_count"])

    def config_part(self):
        """While the file that describes the project cannot be read, nothing may look clean that is not."""
        m = self.m; f35 = m["features"][35]; text = self.read(f35)
        cases = {key: m.get(key) for key in ["wrong", "unknown", "syntax"]} | m.get("cases", {})
        old, new, message = cases.get("wrong") or cases.get("unknown") or cases.get("syntax")
        listed = self.git("ls-files").split("\n")
        known = [(path, head) for pattern, head in CONFIGS for path in listed if re.fullmatch(pattern, path)][:3]
        if not known: self.note("no file that describes the project"); return
        honest = lambda r: not self.complete(r) or len(self.errors(r)) > 0
        for path, head in known:
            good = self.read(path)
            self.write(path, head + good)
            r = self.cw("check", f35); self.note(f"{path} broken, nothing else: {r['status']} {r['reason']} {r['total_count']} ({r.ms} ms)")
            self.write(f35, text + new if old == "" else text.replace(old, new, 1))
            r = self.cw("check", f35); self.step(f"{path} and the file broken: the file", r, honest(r))
            r = self.cw("check", "."); self.step(f"{path} and the file broken: the directory", r, honest(r))
            self.write(path, good)
            r = self.cw("check", f35); self.step(f"{path} corrected: the error is found", r, any(re.search(message, d["message"]) for d in self.errors(r)))
            self.write(f35, text)
            r = self.cw("check", f35); self.step(f"all corrected: the file", r, self.complete(r) and not r["total_count"])
            r = self.cw("check", "."); self.step(f"all corrected: the directory", r, self.complete(r) and not r["total_count"])
            # The same with a server that has never seen a build that works, and what the other commands say.
            self.write(path, head + good); self.write(f35, text + new if old == "" else text.replace(old, new, 1)); self.cw("stop", as_json=False)
            r = self.cw("check", f35); self.step(f"{path} and the file broken, started then: the file", r, honest(r))
            r = self.cw("check", "."); self.step(f"{path} and the file broken, started then: the directory", r, honest(r))
            self.write(path, good)
            r = self.cw("check", f35); self.step(f"{path} corrected, started before: the error is found", r, any(re.search(message, d["message"]) for d in self.errors(r)))
            self.write(f35, text)
            r = self.cw("check", f35); self.step(f"all corrected, started before: the file", r, self.complete(r) and not r["total_count"])
            if "tax" not in m: continue
            uses = self.count(m["tax"]); self.write(path, head + good); self.cw("stop", as_json=False)
            r = self.cw("impact", m["money"], m["tax"]); self.step(f"{path} broken: impact", r, r.code != 0 or r["indexing"] or bool(r["notes"]) or (r["total_count"] or 0) >= uses - m.get("tax_extra", 0) - m.get("unchecked", 0), f"{r['total_count']} of {uses}")
            new_name = m.get("new_tax") or m["tax"] + ("_x" if "_" in m["tax"] else "X")
            r = self.cw("rename", m["money"], m["tax"], new_name); left = self.count(m["tax"]); self.write(path, good)
            self.step(f"{path} broken: rename", r, (left == uses and self.is_clean()) or left <= m.get("unchecked", 0) or bool(r["mentions"]), f"{left} of {uses} left")
            self.note(f"{path} broken: rename {'refused ' + (r.out + r.err).strip()[:160] if left == uses else f'left {left} of {uses}'}"); self.git("checkout", "-q", "--", ".")
            r = self.cw("check", "."); self.step(f"all corrected after the rename: the directory", r, self.complete(r) and not r["total_count"])

    def crowd_part(self):
        """Many files change at once, like with `git pull`, and somebody asks at that moment."""
        m = self.m; f35 = m["features"][35]
        if "signature" not in m: self.note("no case for a crowd: no signature"); return
        old, new, message, files = m["signature"]; money = self.read(m["money"])
        before = {p: self.read(p) for p in self.sources() if p != m["money"]}
        marks = {"vue": "\n<!-- {} -->\n", "svelte": "\n<!-- {} -->\n", "lua": "-- {}\n", "luau": "-- {}\n"} | dict.fromkeys(["py", "rb", "ex", "exs", "sh", "ps1", "psm1"], "# {}\n")
        def touched(path, text, i): kind = path.rsplit(".", 1)[-1]; mark = marks.get(kind, "// {}\n").format(i); return mark + text if kind == "lua" else text + mark
        says_so = lambda r: r["status"] in ("partial", "stale", "unavailable")
        self.cw("check", ".")
        for i in range(3):
            for p, text in before.items(): self.write(p, touched(p, text, i))
            self.write(m["money"], money.replace(old, new, 1))
            r = self.cw("check", f35); self.step(f"{len(before)} files and the callee changed: a caller", r, says_so(r) or (r["total_count"] or 0) > 0)
            for p, text in before.items(): self.write(p, text)
            self.write(m["money"], money)
            r = self.cw("check", f35); self.step(f"{len(before)} files and the callee are back: a caller", r, says_so(r) or not r["total_count"])
            r = self.cw("check", f35); self.step("asked again", r, not r["total_count"])
        for i in range(2):
            self.cw("check", m["money"]); self.cw("check", f35); os.remove(f"{self.dir}/{m['money']}")
            r = self.cw("check", f35); self.step("the callee is deleted: a caller", r, says_so(r) or (r["total_count"] or 0) > 0)
            self.write(m["money"], money)
            r = self.cw("check", f35); self.step("the callee is back: a caller", r, says_so(r) or not r["total_count"])
        r = self.cw("check", "."); self.step("clean after the crowd", r, self.complete(r) and not r["total_count"]); self.step("the crowd left nothing behind", None, self.is_clean(), self.git("status", "--porcelain")[:300])

    def fix_part(self):
        m = self.m
        for key, case in m["fix"].items():
            file = case["file"]; text = self.read(file); assert case["old"] == "" or case["old"] in text, (key, case)
            self.write(file, case["new"] + text if case["old"] == "" else text.replace(case["old"], case["new"], 1))
            r = self.cw("check", "--fix", file); now = self.read(file)
            if case.get("refused"): self.step(f"check --fix, {key}: refused", r, re.search(case["refused"], r.out + r.err) is not None, case["refused"])
            else: self.step(f"check --fix, {key}", r, (re.search(case["expect"], now) is not None) == case.get("present", True), f"expected {case['expect']!r} present={case.get('present', True)} in\n{now[:400]}")
            self.write(file, text)
        self.step("check --fix left nothing behind", None, self.is_clean(), self.git("status", "--porcelain")[:300])

    def read_part(self):
        m = self.m; uses = self.count(m["tax"])
        r = self.cw("impact", m["money"], m["tax"]); uses -= m.get("tax_extra", 0); self.step("impact", r, r["total_count"] == uses - m.get("unchecked", 0) and not r["indexing"] and ("unchecked" not in m or "does not check" in str(r["notes"])), f"expected {uses}")
        r = self.cw("impact", m["cart_file"], m["cart"]); n = self.count(m["cart"]) - m.get("cart_extra", 0); self.step("impact of a type", r, r["total_count"] == n, f"expected {n}, got {r['total_count']}")
        f37, run37 = m["features"][37], m["runs"][37]; n = self.count(run37) - m.get("run_extra", 0)
        r = self.cw("impact", f37, run37); self.step("impact of a feature", r, r["total_count"] == n and not r["indexing"], f"expected {n}, got {r['total_count']}")
        r = self.cw("callers", m["money"], m["tax"], "--depth", "2"); names = {c["name"] for c in (r["root"] or {}).get("callers", [])}
        self.step("callers", r, m.get("calls_tax", m["total"]) in names and m["runs"][3] in names, f"expected {m['total']} and {m['runs'][3]}")
        r = self.cw("callers", m["features"][37], m["runs"][37], "--depth", "3"); tree = json.dumps(r["root"]); self.step("callers of callers", r, m["runs"][38] in tree and m["runs"][39] in tree)
        r = self.cw("context", m["money"], m["tax"]); self.step("context", r, (bool(r["hover"]) or "no_hover" in m) and bool(r["definitions"]) and not r["indexing"])
        r = self.cw("context", m["features"][35], m["tax"]); d = (r["definitions"] or [{}])[0]; self.step("context from a caller", r, d.get("path") == m.get("defined_at", m["money"]), f"expected the definition in {m.get('defined_at', m['money'])}")
        r = self.cw("outline", m["cart_file"]); self.step("outline", r, m["cart"].split(".")[-1] in r.out and m["total"] in r.out)
        r = self.cw("outline", m["features"][35]); self.step("outline of a feature", r, m["runs"][35] in r.out)
        r = self.cw("find", m.get("find", f"{m['cart']}.{m['total']}")); self.step("find", r, any(d["path"] == m["cart_file"] for d in r["definitions"] or []))
        r = self.cw("find", m["runs"][42]); self.step("find a function", r, [d["path"] for d in r["definitions"] or []] == [m["features"][42]] + m.get("declared_42", []))
        r = self.cw("map", "."); self.step("map", r, r["files"] == m["sources"] and (r["most_used"] or [{}])[0].get("path") == m["money"] and m["main"] in [e["path"] for e in r["entries"] or []], f"expected {m['sources']} files, {m['money']} first and the start {m['main']}")
        r = self.cw("unused", "."); found = {u["name"] for u in r["unused"] or []}
        self.step("unused", r, found == {m["unused"]} and not r["unused_files"], f"expected only {m['unused']}: {sorted(found)[:8]} {(r['unused_files'] or [])[:5]}")
        r = self.cw("tests", m["money"]); files = r["test_files"] or []; self.step("tests", r, len(files) >= m["tests"], f"expected {m['tests']}, got {len(files)}")
        r = self.cw("tests", m["features"][36]); files = r["test_files"] or []; self.step("tests of one feature", r, files == m["tests_of_36"], f"expected {m['tests_of_36']}, got {files}")
        if "orphan" in m:
            path, text = m["orphan"]; self.write(path, text); r = self.cw("unused", "."); os.remove(f"{self.dir}/{path}")
            self.step("unused finds a file that nothing imports", r, [f["path"] for f in r["unused_files"] or []] == [path], f"expected {path}: {r['unused_files']}")
        if m.get("can_run_tests"):
            r = self.cw("tests", "--run", m["features"][36]); self.step("tests --run", r, r.code == 0 and all(x["outcome"] == "passed" for x in r["runs"] or []) and bool(r["runs"]))
            money = self.read(m["money"]); old, new = m["breaks_tests"]; assert old in money
            self.write(m["money"], money.replace(old, new, 1)); r = self.cw("tests", "--run", m["money"]); self.write(m["money"], money)
            self.step("tests --run, one fails", r, any(x["outcome"] == "failed" for x in r["runs"] or []) and r.code != 0)
        else: self.note("tests are not run: " + m.get("no_run", "?"))

    def undo(self, what):
        if self.is_clean(): self.step(f"undo {what}", None, False, "nothing was changed before"); return
        r = self.cw("undo"); self.step(f"undo {what}", r, self.is_clean(), "left: " + self.git("status", "--porcelain")[:300])
        if not self.is_clean(): self.git("checkout", "."); self.git("clean", "-fdq")
    def refusal(self, what, run):
        expected = self.expected(what)
        if not expected: return False
        self.step(f"{what}: refused as it should be", run, re.search(expected, run.out + run.err) is not None and self.is_clean(), f"expected {expected!r}")
        if not self.is_clean(): self.git("checkout", "."); self.git("clean", "-fdq")
        return True

    def change_part(self):
        m = self.m; uses = self.count(m["tax"]); new = m.get("new_tax", "addVat")
        r = self.cw("rename", m["money"], m["tax"], new, "--dry-run"); self.step("rename --dry-run changes nothing", r, self.is_clean())
        r = self.cw("rename", m["money"], m["tax"], new)
        if not self.refusal("rename", r):
            left = m.get("unchecked", 0); self.step("rename", r, r["outcome"] in ("done", "renamed") and self.count(m["tax"]) == left == len(r["unchecked"] or []) and self.count(new) == uses - left, f"{self.count(m['tax'])} left, {self.count(new)} of {uses} changed")
            self.step("rename was checked", r, r["status"] == m.get("rename_status", "complete"))
            self.undo("rename")
        r = self.cw("rename", m["money"], m["tax"], m["fmt"])
        if not self.refusal("rename", r): self.step("rename to a name that is taken is undone", r, self.is_clean() and r["outcome"] != "done", "it was done"); self.is_clean() or self.undo("rename to a taken name")
        f33, run33 = m["features"][33], m["runs"][33]; n = self.count(run33)
        r = self.cw("rename", f33, run33, run33 + "x")
        if not self.refusal("rename", r):
            self.step("rename of a feature", r, r["outcome"] in ("done", "renamed") and self.count(run33) == 0 and self.count(run33 + "x") == n and r["status"] == m.get("rename_status", "complete"), f"{self.count(run33)} left, {self.count(run33 + 'x')} of {n} changed"); self.undo("rename of a feature")
        moves = [("move", m["money"], m["moved"])] + ([("move of a feature", f33, m["moved_feature"])] if "moved_feature" in m else [])
        for what, old, to in moves:
            r = self.cw("move", old, to)
            if self.refusal("move", r): continue
            gone = not os.path.exists(f"{self.dir}/{old}") and os.path.exists(f"{self.dir}/{to}")
            self.step(what, r, r["outcome"] == "done" and gone); self.step(f"{what} was checked", r, r["status"] == m.get("move_status", "complete"))
            c = self.cw("check", "."); self.step(f"{what}: clean afterwards", c, self.complete(c) and not (self.errors(c, "error") if m.get("warns_after_move") else c["total_count"])); self.undo(what)
        r = self.cw("delete", m["money"], m["unused"])
        if not self.refusal("delete", r):
            self.step("delete", r, r["outcome"] == "done" and m["unused"] not in self.read(m["money"]) and "Nobody needs this" not in self.read(m["money"]), self.git("diff")[:900]); self.step("delete was checked", r, r["status"] == m.get("delete_status", "complete")); self.undo("delete")
        r = self.cw("delete", m["money"], m["tax"]); self.step("delete of what is used is refused", r, self.is_clean() and r["outcome"] != "done" and len(r["used_by"] or []) > 0 or (self.expected("delete") is not None and self.is_clean()))
        r = self.cw("check", "."); self.step("everything is clean afterwards", r, self.complete(r) and not r["total_count"])

    def review_part(self):
        m = self.m
        f = m["features"][34]; text = self.read(f); old, new = m["edit"]; assert old in text
        self.write(f, text.replace(old, new, 1))
        r = self.cw("review"); changes = json.dumps(r["files"]); self.step("review names what was changed", r, m["runs"][34] in changes and len(r["files"] or []) == 1, f"expected {m['runs'][34]}")
        r = self.cw("review", as_json=False); self.step("review as text", r, r.code == 0 and m["runs"][34] in r.out)
        self.write(f, text)
        r = self.cw("hook", "--file", m["features"][34], as_json=False); self.step("hook, clean", r, r.code == 0 and "complete" in r.out)
        if "wrong" in m or "syntax" in m:
            old, new, message = m.get("wrong") or m["syntax"]
            self.write(f, text + new if old == "" else text.replace(m.get("wrong34", [old])[0] if old not in text else old, new, 1))
            r = self.cw("hook", "--file", f, as_json=False); self.step("hook, with an error", r, re.search(message, r.out + r.err) is not None); self.write(f, text)
        event = {"hook_event_name": "PostToolUse", "tool_name": "Edit", "cwd": self.dir, "session_id": "s", "tool_input": {"file_path": f"{self.dir}/{f}"}, "tool_response": {"filePath": f"{self.dir}/{f}", "success": True}}
        r = self.cw("hook", "--claude", as_json=False, stdin=json.dumps(event)); self.step("hook of the agent", r, r.code == 0)

    def mcp_part(self):
        m = self.m
        p = subprocess.Popen([BIN, "mcp"], cwd=self.dir, env=self.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, encoding="utf-8")
        ids = iter(range(1, 1000))
        def ask(method, params):
            i = next(ids); p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": i, "method": method, "params": params}) + "\n"); p.stdin.flush()
            while True:
                line = p.stdout.readline()
                if not line: raise RuntimeError("the MCP server has ended")
                answer = json.loads(line)
                if answer.get("id") == i: return answer
        ask("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}})
        p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n"); p.stdin.flush()
        def tool(name, want, **arguments):
            at = time.time(); answer = ask("tools/call", {"name": name, "arguments": arguments}); text = json.dumps(answer.get("result", answer), ensure_ascii=False)
            self.step(f"mcp {name}", Run(0, text, "", int((time.time() - at) * 1000)), re.search(want, text) is not None, f"expected {want!r}"); return text
        tool("check", "complete", path=m["features"][35]); tool("context", re.escape(m["tax"]), file=m["money"], symbol=m["tax"]) ; tool("outline", re.escape(m["total"]), file=m["cart_file"])
        tool("impact", re.escape(m["features"][0]), file=m["money"], symbol=m["tax"]); tool("tests", ".", files=[m["money"]]); tool("unused", re.escape(m["unused"]), path="."); tool("review", ".")
        if not self.expected("rename"): tool("rename", "no new errors|renamed", file=m["money"], symbol=m["tax"], new_name=m.get("new_tax", "addVat")); self.undo("rename through mcp")
        if not self.expected("delete"): tool("delete", re.escape(m["unused"]), file=m["money"], symbol=m["unused"]); self.undo("delete through mcp")
        p.stdin.close(); p.wait(10)

    def go(self):
        at = time.time(); print(f"{self.name}: {self.m['files']} files")
        assert self.is_clean(), self.git("status", "--porcelain")[:500]
        for part in ["check", "read", "change", "review", "mcp", "crowd", "config"]:
            if self.wants(part):
                try: getattr(self, f"{part}_part")()
                except (AssertionError, RuntimeError, KeyError, TypeError) as e: self.step(f"{part} part", None, False, f"{type(e).__name__}: {e}"); import traceback; traceback.print_exc(limit=-2)
                if not self.is_clean(): self.git("checkout", "."); self.git("clean", "-fdq"); self.note(f"cleaned up after {part}")
        print(f"{self.name}: {self.passed} passed, {len(self.failed)} failed in {time.time() - at:.0f} s" + (": " + "; ".join(self.failed) if self.failed else ""))
        return not self.failed

ok = [Tester(name).go() for name in names]
sys.exit(0 if all(ok) else 1)
