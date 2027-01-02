from base import Project

class Gleam(Project):
    """A language that is only known from the configuration of the user."""
    name = "gleam"
    tax, fmt, unused, cart = "add_tax", "format_price", "unused_helper", "Cart"
    money, cart_file, main_file = "src/shop/core/money.gleam", "src/shop/core/cart.gleam", "src/shop.gleam"
    ignored = ["build/", "manifest.toml"]
    def run(self, i): return f"run_{i:03d}"
    def feature_path(self, i): return f"src/shop/features/f{i // 10}/feature_{i:03d}.gleam"
    def feature(self, i):
        t = ""
        if self.has_cart(i): t += "import shop/core/cart\n"
        t += "import shop/core/money\n"
        if self.has_previous(i): t += f"import shop/features/f{i // 10}/feature_{i-1:03d}\n"
        t += f"\n/// Feature number {i}.\npub fn {self.run(i)}(amount: Int) -> Int {{\n  let sum = money.{self.tax}(amount + {i})\n"
        if self.has_cart(i): t += f"  let sum = cart.new() |> cart.add(sum) |> cart.{self.total}\n"
        if self.has_previous(i): t += f"  let sum = sum + feature_{i-1:03d}.{self.run(i-1)}(amount)\n"
        if i % 2 == 0: t += f'  let text = money.{self.fmt}("EUR", sum)\n  let sum = case text {{\n    "" -> 0\n    _ -> sum\n  }}\n'
        return t + f"  sum + doubled({i})\n}}\n\nfn doubled(level: Int) -> Int {{\n  level * 2\n}}\n"
    def files(self):
        f = {"gleam.toml": 'name = "shop"\nversion = "1.0.0"\ntarget = "erlang"\n',
             self.money: f"""//// Amounts of money.

/// Adds the tax to a net amount.
pub fn {self.tax}(net: Int) -> Int {{
  net + net / 5
}}

/// Shows an amount to people.
pub fn {self.fmt}(currency: String, amount: Int) -> String {{
  case amount {{
    0 -> "nothing"
    _ -> currency <> " a lot"
  }}
}}

/// Nobody needs this.
pub fn {self.unused}(value: Int) -> Int {{
  value * 3
}}
""",
             self.cart_file: f"""import shop/core/money

/// Things that somebody wants to buy.
pub type {self.cart} {{
  {self.cart}(items: List(Int))
}}

pub fn new() -> {self.cart} {{
  {self.cart}(items: [])
}}

pub fn add(cart: {self.cart}, item: Int) -> {self.cart} {{
  {self.cart}(items: [item, ..cart.items])
}}

/// The sum with tax.
pub fn {self.total}(cart: {self.cart}) -> Int {{
  sum_of(cart.items, 0)
}}

fn sum_of(items: List(Int), sum: Int) -> Int {{
  case items {{
    [] -> sum
    [first, ..rest] -> sum_of(rest, sum + money.{self.tax}(first))
  }}
}}
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = "".join(f"import shop/features/f{i // 10}/feature_{i:03d}\n" for i in last) + "\npub fn main() -> Int {\n  0\n" + "".join(f"  + feature_{i:03d}.{self.run(i)}({i})\n" for i in last) + "}\n"
        for i in range(self.n):
            if self.has_test(i):
                f[f"test/shop/feature_{i:03d}_test.gleam"] = f"import shop/features/f{i // 10}/feature_{i:03d}\n\npub fn run_test() {{\n  let assert True = feature_{i:03d}.{self.run(i)}(1) > 0\n}}\n"
        return f
    def meta(self):
        return dict(extensions=["gleam"], sources=128, comment="//", tests=25, tests_of_36=["test/shop/feature_036_test.gleam"], no_run="it is a language that only the configuration knows",
                    wrong=(f"{self.tax}(amount + 35)", f'{self.tax}("x")', "Type mismatch"), unknown=("doubled(35)", "missing(35)", "Unknown variable"), syntax=("", "\npub fn broken( {\n", "Syntax error"),
                    signature=(f"{self.tax}(net: Int) -> Int {{", f"{self.tax}(net: Int, _more: Int) -> Int {{", "arity", 1), edit=("sum + doubled(34)", "sum + doubled(34) + 1"), wrong34=[f"{self.tax}(amount + 34)"],
                    moved="src/shop/base/money.gleam", new_tax="add_vat", cart_extra=3, calls_tax="sum_of", stops_early=True)
