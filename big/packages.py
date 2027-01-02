# Downloads every file that 'callwake setup' knows, for all systems, and compares checksum, size and layout.
import hashlib, io, os, re, subprocess, sys, tarfile, zipfile
from concurrent.futures import ThreadPoolExecutor
text = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "src", "setup.rs"), encoding="utf-8").read()
text = text[text.index("const PACKAGES"):]; text = text[:text.index("\n];")]
jobs = []
for part in text.split("    Package {")[1:]:
    name = re.search(r'id: (?:"([^"]+)"|([\w:]+))', part); name = name[1] or name[2]
    base = re.search(r'base: "([^"]+)"', part)[1]; layout = re.search(r"layout: (.+?),\n", part)[1]
    files = re.findall(r'\(\s*"(\w*)",\s*"(\w*)",\s*"([^"]+)",\s*"([0-9a-f]{64})",\s*(\d+),?\s*\)', part[part.index("files:"):])
    assert files, part
    jobs += [(name, layout, base + f, system or "all", cpu or "all", digest, int(size)) for system, cpu, f, digest, size in files]
def names(url, data):
    if url.endswith(".zip"): return zipfile.ZipFile(io.BytesIO(data)).namelist()
    if re.search(r"\.tar\.\w+$|\.tgz$", url): return tarfile.open(fileobj=io.BytesIO(data)).getnames()
    return ["a single file"]
def check(job):
    name, layout, url, system, cpu, digest, size = job
    data = subprocess.run(["curl", "-fsSL", "--retry", "3", url], capture_output=True, check=True).stdout
    found = hashlib.sha256(data).hexdigest(); real = len(data) / 1e6
    programs = [n for n in names(url, data) if re.search(r"(^|/)(bin/)?(clangd|jdtls|phpantom_lsp|lua-language-server|luau-lsp|shellcheck|Start-EditorServices)(\.exe|\.ps1|\.bat)?$", n)][:2]
    ok = found == digest and abs(real - size) <= max(2, size * 0.1)
    return f"{'ok  ' if ok else 'FAIL'} {name:28} {system:8} {cpu:8} {real:6.1f} MB (says {size}) {layout} {programs} {url.rsplit('/', 1)[1]}", ok
with ThreadPoolExecutor(4) as pool: results = list(pool.map(check, jobs))
print("\n".join(line for line, _ in results)); print(len(results), "files,", sum(not ok for _, ok in results), "wrong"); sys.exit(any(not ok for _, ok in results))
