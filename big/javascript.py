import re
import typescript

class JavaScript(typescript.TypeScript):
    """Checked with the comments that give the types."""
    name, end, module = "javascript", "js", ".js"
    def t(self, text): return re.sub(r": (number|void|string)(\[\])?", "", text)
    def doc(self, i): return f"\n/**\n * Feature number {i}.\n * @param {{number}} amount\n * @returns {{number}}\n */\n"
    def doubled(self): return "/** @param {number} level */\nfunction doubled(level) {\n  return level * 2;\n}\n"
    def config(self): return {"jsconfig.json": '{\n  "compilerOptions": {\n    "strict": true, "checkJs": true, "noEmit": true, "target": "es2022", "module": "nodenext", "moduleResolution": "nodenext", "types": [], "lib": ["es2022", "dom"]\n  },\n  "include": ["src", "test", "types"]\n}\n'}
    def core(self):
        f = {}
        for path, text in super().core().items():
            text = text.replace("private items: number[] = []", "/** @type {number[]} */\n  items = []")
            text = re.sub(r"/\*\* (.*) \*/\nexport function (\w+)\((\w+): (\w+)\)", r"/**\n * \1\n * @param {\4} \3\n */\nexport function \2(\3: \4)", text)
            f[path] = self.t(text).replace("  add(item)", "  /** @param {number} item */\n  add(item)")
        return f
    def signature(self): return (f"{self.tax}(net)", f"{self.tax}(net, /** @type {{number}} */ rate)", "Expected 2 arguments", 100)
