from base import Project

class Rust(Project):
    name = "rust"
    tax, fmt, unused = "add_tax", "format_price", "unused_helper"
    money, cart_file, main_file = "shop/src/core/money.rs", "shop/src/core/cart.rs", "app/src/main.rs"
    ignored = ["target/", "Cargo.lock"]
    def run(self, i): return f"run_{i:03d}"
    def feature_path(self, i): return f"shop/src/features/f{i // 10}/feature_{i:03d}.rs"
    def feature(self, i):
        t = ""
        if self.has_cart(i): t += f"use crate::core::cart::{self.cart};\n"
        t += f"use crate::core::money::{self.tax};\n" if i % 2 else f"use crate::core::money::{{{self.tax}, {self.fmt}}};\n"
        if self.has_previous(i): t += f"use super::feature_{i-1:03d}::{self.run(i-1)};\n"
        t += f"\n/// Feature number {i}.\npub fn {self.run(i)}(amount: i64) -> i64 {{\n    let {'mut ' if self.has_cart(i) or self.has_previous(i) else ''}sum = {self.tax}(amount + {i});\n"
        if self.has_cart(i): t += f"    let mut cart = {self.cart}::default();\n    cart.add(sum);\n    sum = cart.{self.total}();\n"
        if self.has_previous(i): t += f"    sum += {self.run(i-1)}(amount);\n"
        if i % 2 == 0: t += f"    if {self.fmt}(sum).is_empty() {{\n        return 0;\n    }}\n"
        t += f"    sum + doubled({i})\n}}\n\nfn doubled(level: i64) -> i64 {{\n    level * 2\n}}\n"
        if self.has_test(i): t += f"\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn runs() {{\n        assert!(super::{self.run(i)}(1) > 0);\n    }}\n}}\n"
        return t
    def files(self):
        package = lambda name, more="": f'[package]\nname = "{name}"\nversion = "1.0.0"\nedition = "2021"\n{more}'
        f = {"Cargo.toml": '[workspace]\nmembers = ["shop", "app"]\nresolver = "2"\n', "shop/Cargo.toml": package("shop"), "app/Cargo.toml": package("app", '\n[dependencies]\nshop = { path = "../shop" }\n'),
             "shop/src/lib.rs": "pub mod core;\npub mod features;\n", "shop/src/core/mod.rs": "pub mod cart;\npub mod money;\n", "shop/src/features/mod.rs": "".join(f"pub mod f{d};\n" for d in range(self.n // 10)),
             self.money: f"""//! Amounts of money.

/// Adds the tax to a net amount.
pub fn {self.tax}(net: i64) -> i64 {{
    net + net / 5
}}

/// Shows an amount to people.
pub fn {self.fmt}(amount: i64) -> String {{
    format!("{{}}.{{:02}}", amount / 100, amount % 100)
}}

/// Nobody needs this.
pub fn {self.unused}(value: i64) -> i64 {{
    value * 3
}}
""",
             self.cart_file: f"""use super::money::{self.tax};

/// Things that somebody wants to buy.
#[derive(Default)]
pub struct {self.cart} {{
    items: Vec<i64>,
}}

impl {self.cart} {{
    pub fn add(&mut self, item: i64) {{
        self.items.push(item);
    }}

    /// The sum with tax.
    pub fn {self.total}(&self) -> i64 {{
        self.items.iter().map(|item| {self.tax}(*item)).sum()
    }}
}}
"""}
        for d in range(self.n // 10): f[f"shop/src/features/f{d}/mod.rs"] = "".join(f"pub mod feature_{i:03d};\n" for i in range(d * 10, d * 10 + 10))
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = "".join(f"use shop::features::f{i // 10}::feature_{i:03d}::{self.run(i)};\n" for i in last) + "\nfn main() {\n    let mut sum = 0;\n" + "".join(f"    sum += {self.run(i)}({i});\n" for i in last) + "    println!(\"{sum}\");\n}\n"
        f["shop/tests/money.rs"] = f'use shop::core::money::{{{self.tax}, {self.fmt}}};\n\n#[test]\nfn tax() {{\n    assert_eq!({self.tax}(100), 120);\n    assert_eq!({self.fmt}(1234), "12.34");\n}}\n'
        return f
    def meta(self):
        f31 = self.feature_path(31); use = f"use crate::core::money::{self.tax};\n"
        return dict(extensions=["rs"], sources=117, comment="//", new_tax="add_vat", tests=26, tests_of_36=["shop/src/features/f3/feature_036.rs"] + [self.feature_path(i) for i in range(self.n) if self.has_test(i) and i != 36] + ["shop/tests/money.rs"], can_run_tests=True, breaks_tests=("net / 5", "net / 4"),
                    wrong=(f"{self.tax}(amount + 35)", f'{self.tax}("x")', "mismatched types"), unknown=("doubled(35)\n", "missing(35)\n", "missing"), syntax=("", "\nfn broken( {\n", "expected|unclosed"),
                    signature=(f"{self.tax}(net: i64)", f"{self.tax}(net: i64, _rate: i64)", "argument", 100), edit=("doubled(34)\n", "doubled(34) + 1\n"), wrong34=[f"{self.tax}(amount + 34)"],
                    moved="shop/src/core/cash.rs", orphan=("shop/src/core/orphan.rs", "pub fn nobody() -> i64 {\n    1\n}\n"), warms_up=True,
                    fix={"missing import": dict(file=f31, old=use, new="", expect=rf"use crate::core::money::{self.tax}"),
                         "unused import": dict(file=f31, old=use, new="use crate::core::cart::Cart;\n" + use, expect="cart::Cart", present=False)})
