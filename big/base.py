"""Writes a big project in one language, in which everything that matters is known."""
import json, os, shutil, stat, subprocess, sys

BIG = os.environ.get("BIG") 


def unlink_modules(root):
    """Removes the link to the packages, never what it leads to."""
    link = f"{root}/node_modules"
    if os.path.isjunction(link): os.rmdir(link)

def link_modules(root):
    if os.name != 'nt': return
    import _winapi
    _winapi.CreateJunction(os.path.normpath(f"{BIG}/../tc/web/node_modules"), os.path.normpath(f"{root}/node_modules"))


class Project:
    name = ""          # directory and key
    n = 100            # features
    chain = 10         # how many features call each other
    tax, fmt, unused, cart = "addTax", "formatPrice", "unusedHelper", "Cart"
    total = "total"
    money = cart_file = main_file = ""
    ignored = []

    def feature(self, i): raise NotImplementedError
    def feature_path(self, i): raise NotImplementedError
    def run(self, i): return f"run{i:03d}"
    def has_cart(self, i): return i % 5 == 0
    def has_previous(self, i): return i % self.chain != 0
    def has_test(self, i): return i % 4 == 0
    def last_ones(self): return [i for i in range(self.n) if i % self.chain == self.chain - 1]
    def files(self): raise NotImplementedError  # {path: text}
    def meta(self): return {}
    def setup(self, root): pass

    def write(self):
        root = f"{BIG}/{self.name}"
        if os.path.isdir(root):
            unlink_modules(root)
            def force(func, path, _): os.chmod(path, stat.S_IWRITE); func(path)
            shutil.rmtree("\\\\?\\" + os.path.abspath(root), onerror=force)
        files = self.files()
        for path, text in files.items():
            full = f"{root}/{path}"
            os.makedirs(os.path.dirname(full), exist_ok=True)
            with open(full, "w", encoding="utf-8", newline="\n") as f: f.write(text)
        git = lambda *a: subprocess.run(["git", "-C", root, *a], check=True, capture_output=True)
        git("init", "-q"); git("config", "user.name", "a"); git("config", "user.email", "a@b.c")
        git("config", "core.autocrlf", "false")
        with open(f"{root}/.git/info/exclude", "a") as f: f.write("\n".join(self.ignored) + "\n")
        git("add", "-A"); git("commit", "-qm", "start")
        self.setup(root)
        meta = dict(name=self.name, n=self.n, tax=self.tax, fmt=self.fmt, unused=self.unused, cart=self.cart, total=self.total,
                    money=self.money, cart_file=self.cart_file, main=self.main_file, moved=None, runs=[self.run(i) for i in range(self.n)],
                    features=[self.feature_path(i) for i in range(self.n)], files=len(files))
        meta.update(self.meta())
        with open(f"{BIG}/{self.name}.json", "w") as f: json.dump(meta, f, indent=1)
        print(f"{self.name}: {len(files)} files, {sum(t.count(chr(10)) for t in files.values())} lines")
