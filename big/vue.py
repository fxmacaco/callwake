from base import Project, link_modules

MONEY = """/** Adds the tax to a net amount. */
export function {tax}(net: number): number {{
  return net + Math.floor(net / 5)
}}

/** Shows an amount to people. */
export function {fmt}(amount: number): string {{
  return (amount / 100).toFixed(2)
}}

/** Nobody needs this. */
export function {unused}(value: number): number {{
  return value * 3
}}

export function doubled(level: number): number {{
  return level * 2
}}
"""
CART = """import {{ {tax} }} from './money'

/** Things that somebody wants to buy. */
export class {cart} {{
  private items: number[] = []

  add(item: number): void {{
    this.items.push(item)
  }}

  /** The sum with tax. */
  {total}(): number {{
    return this.items.reduce((sum, item) => sum + {tax}(item), 0)
  }}
}}
"""

class Vue(Project):
    name, end = "vue", "vue"
    money, cart_file, main_file = "src/core/money.ts", "src/core/cart.ts", "src/main.ts"
    ignored = ["node_modules"]
    dependency = '"vue": "^3.5.0"'
    def feature_path(self, i): return f"src/features/f{i // 10}/Feature{i:03d}.{self.end}"
    def script(self, i):
        t = f"import {{ {self.tax}, doubled, {self.fmt} }} from '../../core/money'\n"
        if self.has_cart(i): t += f"import {{ {self.cart} }} from '../../core/cart'\n"
        if self.has_previous(i): t += f"import {{ {self.run(i-1)} }} from './Feature{i-1:03d}.{self.end}'\n"
        t += f"\n/** Feature number {i}. */\nexport function {self.run(i)}(amount: number): number {{\n  let sum = {self.tax}(amount + {i})\n"
        if self.has_cart(i): t += f"  const cart = new {self.cart}()\n  cart.add(sum)\n  sum = cart.{self.total}()\n"
        if self.has_previous(i): t += f"  sum += {self.run(i-1)}(amount)\n"
        return t + f"  sum += doubled({i})\n  return sum\n}}\n"
    def feature(self, i):
        t = f'<script lang="ts">\n{self.script(i)}</script>\n\n<script setup lang="ts">\n'
        if self.has_previous(i): t += f"import Feature{i-1:03d} from './Feature{i-1:03d}.vue'\n\n"
        t += f"const props = defineProps<{{ amount: number }}>()\nconst level = doubled({i})\n</script>\n\n<template>\n  <section :title=\"{self.fmt}({self.run(i)}(props.amount))\">\n"
        if self.has_previous(i): t += f'    <Feature{i-1:03d} :amount="props.amount + 1" />\n'
        return t + f"    {{{{ {self.fmt}({self.tax}(level)) }}}}\n  </section>\n</template>\n"
    def app(self, last): return "<script setup lang=\"ts\">\n" + "".join(f"import Feature{i:03d} from './features/f{i // 10}/Feature{i:03d}.vue'\n" for i in last) + "</script>\n\n<template>\n  <main>\n" + "".join(f'    <Feature{i:03d} :amount="{i}" />\n' for i in last) + "  </main>\n</template>\n"
    def main(self, last): return "import { createApp } from 'vue'\nimport App from './App.vue'\n" + "".join(f"import {{ {self.run(i)} }} from './features/f{i // 10}/Feature{i:03d}.vue'\n" for i in last) + "\nlet sum = 0\n" + "".join(f"sum += {self.run(i)}({i})\n" for i in last) + "createApp(App).mount('#app' + sum)\n"
    types = '[]'
    def files(self):
        names = dict(tax=self.tax, fmt=self.fmt, unused=self.unused, cart=self.cart, total=self.total)
        f = {"package.json": '{\n  "name": "shop",\n  "private": true,\n  "type": "module",\n  "dependencies": { ' + self.dependency + ' }\n}\n',
             "tsconfig.json": '{\n  "compilerOptions": {\n    "strict": true, "noEmit": true, "target": "es2022", "module": "esnext", "moduleResolution": "bundler",\n    "types": ' + self.types + ', "lib": ["es2022", "dom"]\n  },\n  "include": ["src", "tests"]\n}\n',
             self.money: MONEY.format(**names), self.cart_file: CART.format(**names)}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[f"src/App.{self.end}"] = self.app(last)
        f[self.main_file] = self.main(last)
        f["tests/core/money.spec.ts"] = f"import {{ {self.tax}, {self.fmt} }} from '../../src/core/money'\n\nif ({self.tax}(100) !== 120) throw new Error('tax')\nif ({self.fmt}(1234) !== '12.34') throw new Error('format')\n"
        for i in range(self.n):
            if self.has_test(i): f[f"tests/features/Feature{i:03d}.spec.ts"] = f"import {{ {self.run(i)} }} from '../../{self.feature_path(i)}'\n\nif ({self.run(i)}(1) <= 0) throw new Error('run')\n"
        return f
    def setup(self, root): link_modules(root)
    def meta(self):
        f31 = self.feature_path(31); money = f"import {{ {self.tax}, doubled, {self.fmt} }} from '../../core/money'\n"
        return dict(orphan=(f"src/extra/Orphan.{self.end}", '<script lang="ts">\nconst nobody = 1;\n</script>\n\n<p>nobody</p>\n'), extensions=[self.end, "ts"], sources=130, tests=26, tests_of_36=["tests/features/Feature036.spec.ts"], no_run="no test runner in the project",
                    wrong=(f"{self.tax}(amount + 35)", f"{self.tax}('x')", "not assignable"), unknown=("  return sum\n", "  return missing\n", "missing"), syntax=(f"let sum = {self.tax}", f"let sum = = {self.tax}", "xpression expected|nexpected"),
                    cases=self.cases(),
                    signature=(f"{self.tax}(net: number)", f"{self.tax}(net: number, rate: number)", "Expected 2 arguments", 100), edit=("  return sum\n", "  return sum + 1\n"), wrong34=[f"{self.tax}(amount + 34)"],
                    moved="src/base/money.ts", moved_feature=f"src/extra/Feature033.{self.end}", fix={"missing import": dict(file=f31, old=money, new="", expect=rf"import \{{[^}}]*{self.tax}[^}}]*\}} from .\.\./\.\./core/money"),
                        "unused import": dict(file=f31, old=money, new=money + "import { Cart } from '../../core/cart'\n", expect="core/cart", present=False)})
    def cases(self): return {"wrong property in the page": (':amount="props.amount + 1"', ":amount=\"'x'\"", "not assignable"),
                             "unknown name in the page": (f"{{{{ {self.fmt}(", "{{ formatPrise(", "formatPrise")}
