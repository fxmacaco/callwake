import vue

class Svelte(vue.Vue):
    name, end = "svelte", "svelte"
    dependency = '"svelte": "^5.0.0"'
    types = '["svelte"]'
    def feature(self, i):
        body = "".join("  " + l if l.strip() else l for l in self.script(i).splitlines(True))
        t = f'<script module lang="ts">\n{body}</script>\n\n<script lang="ts">\n'
        if self.has_previous(i): t += f"  import Feature{i-1:03d} from './Feature{i-1:03d}.svelte'\n\n"
        t += f"  let {{ amount }}: {{ amount: number }} = $props()\n  const level = doubled({i})\n</script>\n\n<section title={{{self.fmt}({self.run(i)}(amount))}}>\n"
        if self.has_previous(i): t += f'  <Feature{i-1:03d} amount={{amount + 1}} />\n'
        return t + f"  {{{self.fmt}({self.tax}(level))}}\n</section>\n"
    def app(self, last): return "<script lang=\"ts\">\n" + "".join(f"  import Feature{i:03d} from './features/f{i // 10}/Feature{i:03d}.svelte'\n" for i in last) + "</script>\n\n<main>\n" + "".join(f'  <Feature{i:03d} amount={{{i}}} />\n' for i in last) + "</main>\n"
    def main(self, last): return "import { mount } from 'svelte'\nimport App from './App.svelte'\n" + "".join(f"import {{ {self.run(i)} }} from './features/f{i // 10}/Feature{i:03d}.svelte'\n" for i in last) + "\nlet sum = 0\n" + "".join(f"sum += {self.run(i)}({i})\n" for i in last) + "mount(App, { target: document.body, props: {} })\nconsole.log(sum)\n"
    def cases(self): return {"wrong property in the page": ("amount={amount + 1}", "amount={'x'}", "not assignable"),
                             "unknown name in the page": (f"  {{{self.fmt}(", "  {formatPrise(", "formatPrise")}
