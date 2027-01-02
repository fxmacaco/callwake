import os
from base import Project

class Cpp(Project):
    name, end, head = "cpp", "cpp", "hpp"
    tax, fmt, unused = "add_tax", "format_price", "unused_helper"
    ignored = ["build/", ".cache/"]
    compiler = "-std=c++17"
    def __init__(self):
        self.money, self.cart_file, self.main_file = f"src/core/money.{self.head}", f"src/core/cart.{self.head}", f"src/main.{self.end}"
    def run(self, i): return f"run_{i:03d}"
    def feature_path(self, i): return f"src/features/f{i // 10}/feature_{i:03d}.{self.end}"
    def header_path(self, i): return f"src/features/f{i // 10}/feature_{i:03d}.{self.head}"
    def use_cart(self): return f"    {self.cart} cart;\n    cart.add(sum);\n    sum = cart.{self.total}();\n"
    def use_fmt(self): return f"    if ({self.fmt}(sum).empty()) return 0;\n"
    def feature(self, i):
        t = f'#include "feature_{i:03d}.{self.head}"\n\n'
        if self.has_cart(i): t += f'#include "core/cart.{self.head}"\n'
        t += f'#include "core/money.{self.head}"\n'
        if self.has_previous(i): t += f'#include "feature_{i-1:03d}.{self.head}"\n'
        t += f"\nstatic int doubled(int level) {{ return level * 2; }}\n\nint {self.run(i)}(int amount) {{\n    int sum = {self.tax}(amount + {i});\n"
        if self.has_cart(i): t += self.use_cart()
        if self.has_previous(i): t += f"    sum += {self.run(i-1)}(amount);\n"
        if i % 2 == 0: t += self.use_fmt()
        return t + f"    return sum + doubled({i});\n}}\n"
    def core(self):
        return {self.money: f"""#pragma once

#include <string>

/// Adds the tax to a net amount.
int {self.tax}(int net);

/// Shows an amount to people.
std::string {self.fmt}(int amount);

/// Nobody needs this.
int {self.unused}(int value);
""", "src/core/money.cpp": f"""#include "money.hpp"

int {self.tax}(int net) {{ return net + net / 5; }}

std::string {self.fmt}(int amount) {{ return std::to_string(amount / 100) + "." + std::to_string(amount % 100); }}

int {self.unused}(int value) {{ return value * 3; }}
""", self.cart_file: f"""#pragma once

#include <vector>

#include "money.hpp"

/// Things that somebody wants to buy.
class {self.cart} {{
public:
    void add(int item) {{ items_.push_back(item); }}

    /// The sum with tax.
    int {self.total}() const {{
        int sum = 0;
        for (int item : items_) sum += {self.tax}(item);
        return sum;
    }}

private:
    std::vector<int> items_;
}};
"""}
    def main(self, last): return f"#include <iostream>\n\n" + "".join(f'#include "features/f{i // 10}/feature_{i:03d}.{self.head}"\n' for i in last) + "\nint main() {\n    int sum = 0;\n" + "".join(f"    sum += {self.run(i)}({i});\n" for i in last) + "    std::cout << sum;\n}\n"
    def files(self):
        f = {"compile_flags.txt": f"{self.compiler}\n-Isrc\n-Wall\n" + ("--target=x86_64-w64-mingw32\n" if os.name == "nt" else ""), **self.core()}
        for i in range(self.n):
            f[self.feature_path(i)] = self.feature(i)
            f[self.header_path(i)] = f"#pragma once\n\n/// Feature number {i}.\nint {self.run(i)}(int amount);\n"
        f[self.main_file] = self.main(self.last_ones())
        f[f"tests/money_test.{self.end}"] = f'#include "core/money.{self.head}"\n\nint main() {{ return {self.tax}(100) == 120 ? 0 : 1; }}\n'
        for i in range(self.n):
            if self.has_test(i): f[f"tests/feature_{i:03d}_test.{self.end}"] = f'#include "features/f{i // 10}/feature_{i:03d}.{self.head}"\n\nint main() {{ return {self.run(i)}(1) > 0 ? 0 : 1; }}\n'
        return f
    sources = 230
    extensions = ["cpp", "hpp"]
    def meta(self):
        e, h = self.end, self.head
        return dict(extensions=self.extensions, sources=self.sources, comment="//", new_tax="add_vat", tests=26, tests_of_36=[f"tests/feature_036_test.{e}"], no_run="no build directory of CMake",
                    wrong=(f"{self.tax}(amount + 35)", f'{self.tax}({{1, 2}})', "init|excess|incompatible|No matching"), unknown=("doubled(35);", "missing(35);", "missing"), syntax=("", "\nint broken( {\n", "xpected"),
                    signature=(f"{self.tax}(int net);", f"{self.tax}(int net, int rate);", "argument|few|No matching", 100), edit=("doubled(34);", "doubled(34) + 1;"), wrong34=[f"{self.tax}(amount + 34)"],
                    moved=f"src/base/money.{h}", defined_at=f"src/core/money.{e}", declared_42=[self.header_path(42)])
