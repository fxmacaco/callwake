from base import Project

class TypeScript(Project):
    name, end, module = "typescript", "ts", ".ts"
    ignored = ["node_modules"]
    def __init__(self):
        e = self.end
        self.money, self.cart_file, self.main_file = f"src/core/money.{e}", f"src/core/cart.{e}", f"src/main.{e}"
    def t(self, text): return text  # annotations as they are
    def feature_path(self, i): return f"src/features/f{i // 10}/feature{i:03d}.{self.end}"
    def feature(self, i):
        m = self.module
        t = f"import {{ {self.tax}, {self.fmt} }} from '../../core/money{m}';\n" if i % 2 == 0 else f"import {{ {self.tax} }} from '../../core/money{m}';\n"
        if self.has_cart(i): t += f"import {{ {self.cart} }} from '../../core/cart{m}';\n"
        if self.has_previous(i): t += f"import {{ {self.run(i-1)} }} from './feature{i-1:03d}{m}';\n"
        t += self.doc(i) + self.t(f"export function {self.run(i)}(amount: number): number {{\n  let sum = {self.tax}(amount + {i});\n")
        if self.has_cart(i): t += f"  const cart = new {self.cart}();\n  cart.add(sum);\n  sum = cart.{self.total}();\n"
        if self.has_previous(i): t += f"  sum += {self.run(i-1)}(amount);\n"
        if i % 2 == 0: t += f"  if ({self.fmt}(sum) === '') return 0;\n"
        return t + f"  return sum + doubled({i});\n}}\n\n" + self.doubled()
    def doc(self, i): return f"\n/** Feature number {i}. */\n"
    def doubled(self): return "function doubled(level: number): number {\n  return level * 2;\n}\n"
    def config(self): return {"tsconfig.json": '{\n  "compilerOptions": {\n    "strict": true, "noEmit": true, "target": "es2022", "module": "nodenext", "moduleResolution": "nodenext",\n    "allowImportingTsExtensions": true, "erasableSyntaxOnly": true, "types": [], "lib": ["es2022", "dom"]\n  },\n  "include": ["src", "test", "types"]\n}\n'}
    def core(self):
        return {self.money: f"""/** Adds the tax to a net amount. */
export function {self.tax}(net: number): number {{
  return net + Math.floor(net / 5);
}}

/** Shows an amount to people. */
export function {self.fmt}(amount: number): string {{
  return (amount / 100).toFixed(2);
}}

/** Nobody needs this. */
export function {self.unused}(value: number): number {{
  return value * 3;
}}
""",
                self.cart_file: f"""import {{ {self.tax} }} from './money{self.module}';

/** Things that somebody wants to buy. */
export class {self.cart} {{
  private items: number[] = [];

  add(item: number): void {{
    this.items.push(item);
  }}

  /** The sum with tax. */
  {self.total}(): number {{
    return this.items.reduce((sum, item) => sum + {self.tax}(item), 0);
  }}
}}
"""}
    def files(self):
        f = {"types/node.d.ts": "declare module 'node:test' {\n  export function test(name: string, run: () => void): void;\n}\ndeclare module 'node:assert' {\n  const assert: { ok(value: unknown): void; strictEqual(a: unknown, b: unknown): void };\n  export default assert;\n}\n", "package.json": '{\n  "name": "shop",\n  "private": true,\n  "type": "module",\n  "scripts": { "test": "node --test" }\n}\n', **self.config(), **self.core()}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones(); m = self.module; e = self.end
        f[self.main_file] = "".join(f"import {{ {self.run(i)} }} from './features/f{i // 10}/feature{i:03d}{m}';\n" for i in last) + "\nlet sum = 0;\n" + "".join(f"sum += {self.run(i)}({i});\n" for i in last) + "console.log(sum);\n"
        f[f"test/core/money.test.{e}"] = f"import {{ test }} from 'node:test';\nimport assert from 'node:assert';\nimport {{ {self.tax}, {self.fmt} }} from '../../src/core/money{m}';\n\ntest('tax', () => {{\n  assert.strictEqual({self.tax}(100), 120);\n  assert.strictEqual({self.fmt}(1234), '12.34');\n}});\n"
        for i in range(self.n):
            if self.has_test(i): f[f"test/features/feature{i:03d}.test.{e}"] = f"import {{ test }} from 'node:test';\nimport assert from 'node:assert';\nimport {{ {self.run(i)} }} from '../../src/features/f{i // 10}/feature{i:03d}{m}';\n\ntest('run', () => {{\n  assert.ok({self.run(i)}(1) > 0);\n}});\n"
        return f
    def meta(self):
        e = self.end; f31 = self.feature_path(31); money = f"import {{ {self.tax} }} from '../../core/money{self.module}';\n"
        return dict(extensions=[e], sources=130, comment="//", tests=26, tests_of_36=[f"test/features/feature036.test.{e}"], can_run_tests=True, breaks_tests=("net / 5", "net / 4"),
                    wrong=(f"{self.tax}(amount + 35)", f"{self.tax}('x')", "not assignable"), unknown=("doubled(35)", "missing(35)", "missing"), syntax=("", "\nexport function broken( {\n", "expected"),
                    signature=self.signature(), edit=("doubled(34)", "doubled(34) + 1"), wrong34=[f"{self.tax}(amount + 34)"],
                    moved=f"src/base/money.{e}", moved_feature=f"src/extra/feature033.{e}", orphan=(f"src/extra/orphan.{e}", "export const nobody = 1;\n"),
                    fix={"missing import": dict(file=f31, old=money, new="", expect=rf"import \{{ {self.tax} \}} from .\.\./\.\./core/money"),
                         "unused import": dict(file=f31, old=money, new=money + f"import {{ Cart }} from '../../core/cart{self.module}';\n", expect="core/cart", present=False)})
    def signature(self): return (f"{self.tax}(net: number)", f"{self.tax}(net: number, rate: number)", "Expected 2 arguments", 100)
