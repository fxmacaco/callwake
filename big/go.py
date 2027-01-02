from base import Project

class Go(Project):
    name = "go"
    tax, fmt, unused, total = "AddTax", "FormatPrice", "UnusedHelper", "Total"
    money, cart_file, main_file = "core/money.go", "cart/cart.go", "main.go"
    def run(self, i): return f"Run{i:03d}"
    def feature_path(self, i): return f"features/f{i // 10}/feature_{i:03d}.go"
    def feature(self, i):
        imports = (['"example.com/shop/cart"'] if self.has_cart(i) else []) + ['"example.com/shop/core"']
        t = f"package f{i // 10}\n\nimport " + (imports[0] if len(imports) == 1 else "(\n" + "".join(f"\t{x}\n" for x in imports) + ")") + "\n"
        t += f"\n// {self.run(i)} is feature number {i}.\nfunc {self.run(i)}(amount int) int {{\n\tsum := core.{self.tax}(amount + {i})\n"
        if self.has_cart(i): t += f"\tbasket := cart.{self.cart}{{}}\n\tbasket.Add(sum)\n\tsum = basket.{self.total}()\n"
        if self.has_previous(i): t += f"\tsum += {self.run(i-1)}(amount)\n"
        if i % 2 == 0: t += f'\tif core.{self.fmt}(sum) == "" {{\n\t\treturn 0\n\t}}\n'
        return t + f"\treturn sum + doubled{i:03d}({i})\n}}\n\nfunc doubled{i:03d}(level int) int {{\n\treturn level * 2\n}}\n"
    def files(self):
        f = {"go.mod": "module example.com/shop\n\ngo 1.27\n",
             self.money: f"""// Package core has amounts of money.
package core

import "fmt"

// {self.tax} adds the tax to a net amount.
func {self.tax}(net int) int {{
	return net + net/5
}}

// {self.fmt} shows an amount to people.
func {self.fmt}(amount int) string {{
	return fmt.Sprintf("%d.%02d", amount/100, amount%100)
}}

// Nobody needs this.
func {self.unused}(value int) int {{
	return value * 3
}}
""",
             self.cart_file: f"""// Package cart has what somebody wants to buy.
package cart

import "example.com/shop/core"

// {self.cart} has things that somebody wants to buy.
type {self.cart} struct {{
	items []int
}}

// Add puts something in.
func (c *{self.cart}) Add(item int) {{
	c.items = append(c.items, item)
}}

// {self.total} is the sum with tax.
func (c *{self.cart}) {self.total}() int {{
	sum := 0
	for _, item := range c.items {{
		sum += core.{self.tax}(item)
	}}
	return sum
}}
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = "package main\n\nimport (\n\t\"fmt\"\n\n" + "".join(f'\t"example.com/shop/features/f{i // 10}"\n' for i in last) + ")\n\nfunc main() {\n\tsum := 0\n" + "".join(f"\tsum += f{i // 10}.{self.run(i)}({i})\n" for i in last) + "\tfmt.Println(sum)\n}\n"
        f["core/money_test.go"] = f'package core\n\nimport "testing"\n\nfunc TestTax(t *testing.T) {{\n\tif {self.tax}(100) != 120 || {self.fmt}(1234) != "12.34" {{\n\t\tt.Fail()\n\t}}\n}}\n'
        for i in range(self.n):
            if self.has_test(i): f[f"features/f{i // 10}/feature_{i:03d}_test.go"] = f"package f{i // 10}\n\nimport \"testing\"\n\nfunc Test{self.run(i)}(t *testing.T) {{\n\tif {self.run(i)}(1) <= 0 {{\n\t\tt.Fail()\n\t}}\n}}\n"
        return f
    def meta(self):
        f31 = self.feature_path(31)
        return dict(extensions=["go"], sources=129, comment="//", new_tax="AddVat", tests=26, tests_of_36=self.tests_of_36(), can_run_tests=True, breaks_tests=("net/5", "net/4"),
                    wrong=(f"{self.tax}(amount + 35)", f'{self.tax}("x")', "cannot use"), unknown=("doubled035(35)", "missing(35)", "missing"), syntax=("", "\nfunc broken( {\n", "expected"),
                    signature=(f"{self.tax}(net int)", f"{self.tax}(net int, rate int)", "not enough arguments", 100), edit=("doubled034(34)", "doubled034(34) + 1"), wrong34=[f"{self.tax}(amount + 34)"],
                    moved="base/money.go", find="Cart.Total", expect={"move": "package|Go"},
                    fix={"missing import": dict(file=f31, old='import "example.com/shop/core"\n', new="", expect=r"example\.com/shop/core"),
                         "unused import": dict(file=f31, old='import "example.com/shop/core"\n', new='import (\n\t"example.com/shop/cart"\n\t"example.com/shop/core"\n)\n', expect="shop/cart", present=False)})
    def tests_of_36(self): return ["features/f3/feature_032_test.go", "features/f3/feature_036_test.go"]
