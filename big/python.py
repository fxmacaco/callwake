from base import Project

class Python(Project):
    name = "python"
    tax, fmt, unused = "add_tax", "format_price", "unused_helper"
    money, cart_file, main_file = "shop/core/money.py", "shop/core/cart.py", "shop/__main__.py"
    ignored = [".venv", "__pycache__/", ".pytest_cache/"]
    def run(self, i): return f"run_{i:03d}"
    def feature_path(self, i): return f"shop/features/f{i // 10}/feature_{i:03d}.py"
    def feature(self, i):
        t = f'"""Feature number {i}."""\n\n'
        if self.has_cart(i): t += f"from shop.core.cart import {self.cart}\n"
        t += f"from shop.core.money import {self.tax}{', ' + self.fmt if i % 2 == 0 else ''}\n"
        if self.has_previous(i): t += f"from .feature_{i-1:03d} import {self.run(i-1)}\n"
        t += f"\n\ndef {self.run(i)}(amount: int) -> int:\n    total = {self.tax}(amount + {i})\n"
        if self.has_cart(i): t += f"    cart = {self.cart}()\n    cart.add(total)\n    total = cart.{self.total}()\n"
        if self.has_previous(i): t += f"    total += {self.run(i-1)}(amount)\n"
        if i % 2 == 0: t += f"    if not {self.fmt}(total):\n        return 0\n"
        return t + f"    return total + _doubled({i})\n\n\ndef _doubled(level: int) -> int:\n    return level * 2\n"
    def files(self):
        f = {"pyproject.toml": '[project]\nname = "shop"\nversion = "1.0.0"\n\n[tool.pytest.ini_options]\npythonpath = ["."]\n', "shop/__init__.py": "", "shop/core/__init__.py": "", "shop/features/__init__.py": "",
             self.money: f'''"""Amounts of money."""


def {self.tax}(net: int) -> int:
    """Adds the tax to a net amount."""
    return net + net // 5


def {self.fmt}(amount: int) -> str:
    """Shows an amount to people."""
    return f"{{amount / 100:.2f}}"


def {self.unused}(value: int) -> int:
    """Nobody needs this."""
    return value * 3
''',
             self.cart_file: f'''from shop.core.money import {self.tax}


class {self.cart}:
    """Things that somebody wants to buy."""

    def __init__(self) -> None:
        self.items: list[int] = []

    def add(self, item: int) -> None:
        self.items.append(item)

    def {self.total}(self) -> int:
        """The sum with tax."""
        return sum({self.tax}(item) for item in self.items)
'''}
        for d in range(self.n // 10): f[f"shop/features/f{d}/__init__.py"] = ""
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = "".join(f"from shop.features.f{i // 10}.feature_{i:03d} import {self.run(i)}\n" for i in last) + "\ntotal = 0\n" + "".join(f"total += {self.run(i)}({i})\n" for i in last) + "print(total)\n"
        f["tests/test_money.py"] = f"from shop.core.money import {self.tax}, {self.fmt}\n\n\ndef test_tax():\n    assert {self.tax}(100) == 120\n    assert {self.fmt}(1234) == \"12.34\"\n"
        for i in range(self.n):
            if self.has_test(i): f[f"tests/test_feature_{i:03d}.py"] = f"from shop.features.f{i // 10}.feature_{i:03d} import {self.run(i)}\n\n\ndef test_run():\n    assert {self.run(i)}(1) > 0\n"
        return f
    def meta(self):
        f31 = self.feature_path(31); money = f"from shop.core.money import {self.tax}\n"
        return dict(extensions=["py"], sources=142, comment="#", new_tax="add_vat", tests=26, tests_of_36=["tests/test_feature_036.py"], can_run_tests=True, breaks_tests=("net // 5", "net // 4"),
                    wrong=(f"{self.tax}(amount + 35)", f'{self.tax}("x")', "not assignable"), unknown=("_doubled(35)", "missing(35)", "missing"), syntax=("", "\ndef broken(:\n    pass\n", "xpected"),
                    signature=(f"{self.tax}(net: int)", f"{self.tax}(net: int, _rate: int)", "rate", 100), edit=("_doubled(34)", "_doubled(34) + 1"), wrong34=[f"{self.tax}(amount + 34)"],
                    moved="shop/base/money.py", moved_feature="shop/extra/feature_033.py", orphan=("shop/core/orphan.py", "def nobody() -> int:\n    return 1\n"),
                    fix={"missing import": dict(file=f31, old=money, new="", expect=rf"from shop\.core\.money import {self.tax}"),
                         "unused import": dict(file=f31, old=money, new="from shop.core.cart import Cart\n" + money, expect="core.cart", present=False)})
