from base import Project

class Luau(Project):
    name = "luau"
    money, cart_file, main_file = "src/core/Money.luau", "src/core/Cart.luau", "src/main.luau"
    def feature_path(self, i): return f"src/features/f{i // 10}/Feature{i:03d}.luau"
    def feature(self, i):
        t = '--!strict\nlocal Money = require("../../core/Money")\n'
        if self.has_cart(i): t += 'local Cart = require("../../core/Cart")\n'
        if self.has_previous(i): t += f'local previous = require("./Feature{i-1:03d}")\n'
        t += f"\n-- Feature number {i}.\nlocal M = {{}}\n\nlocal function doubled{i:03d}(level: number): number\n\treturn level * 2\nend\n\nfunction M.{self.run(i)}(amount: number): number\n\tlocal sum = Money.{self.tax}(amount + {i})\n"
        if self.has_cart(i): t += f"\tlocal cart = Cart.new()\n\tcart:add(sum)\n\tsum = cart:{self.total}()\n"
        if self.has_previous(i): t += f"\tsum += previous.{self.run(i-1)}(amount)\n"
        if i % 2 == 0: t += f'\tassert(Money.{self.fmt}(sum) ~= "")\n'
        return t + f"\tsum += doubled{i:03d}({i})\n\treturn sum\nend\n\nreturn M\n"
    def files(self):
        f = {".luaurc": '{\n  "languageMode": "strict"\n}\n',
             self.money: f"""--!strict
-- Amounts of money.
local M = {{}}

-- Adds the tax to a net amount.
function M.{self.tax}(net: number): number
	return net + net // 5
end

-- Shows an amount to people.
function M.{self.fmt}(amount: number): string
	return string.format("%d.%02d", amount // 100, amount % 100)
end

-- Nobody needs this.
function M.{self.unused}(value: number): number
	return value * 3
end

return M
""",
             self.cart_file: f"""--!strict
local Money = require("./Money")

-- Things that somebody wants to buy.
local {self.cart} = {{}}
{self.cart}.__index = {self.cart}

export type {self.cart} = typeof(setmetatable({{}} :: {{ items: {{ number }} }}, {self.cart}))

function {self.cart}.new(): {self.cart}
	return setmetatable({{ items = {{}} :: {{ number }} }}, {self.cart})
end

function {self.cart}.add(self: {self.cart}, item: number)
	table.insert(self.items, item)
end

-- The sum with tax.
function {self.cart}.{self.total}(self: {self.cart}): number
	local sum = 0
	for _, item in self.items do
		sum += Money.{self.tax}(item)
	end
	return sum
end

return {self.cart}
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = "--!strict\n" + "".join(f'local Feature{i:03d} = require("./features/f{i//10}/Feature{i:03d}")\n' for i in last) + "\nlocal sum = 0\n" + "".join(f"sum += Feature{i:03d}.{self.run(i)}({i})\n" for i in last) + "print(sum)\n"
        f["tests/core/Money.spec.luau"] = f'--!strict\nlocal Money = require("../../src/core/Money")\n\nassert(Money.{self.tax}(100) == 120)\nassert(Money.{self.fmt}(1234) == "12.34")\n'
        for i in range(self.n):
            if self.has_test(i):
                f[f"tests/features/Feature{i:03d}.spec.luau"] = f'--!strict\nlocal feature = require("../../src/features/f{i//10}/Feature{i:03d}")\n\nassert(feature.{self.run(i)}(1) > 0)\n'
        return f
    def meta(self):
        return dict(extensions=["luau"], sources=129, comment="--", tests=26, tests_of_36=["tests/features/Feature036.spec.luau"], no_run="there is no usual runner",
                    wrong=(f"{self.tax}(amount + 35)", f'{self.tax}("x")', "number"), unknown=("return sum\n", "return missing\n", "Unknown global 'missing'"), syntax=("", "\nlocal function broken( then\n", "xpected"),
                    signature=(f"function M.{self.tax}(net: number)", f"function M.{self.tax}(net: number, rate: number)", "argument", 100), edit=("return sum\n", "return sum + 1\n"), wrong34=[f"{self.tax}(amount + 34)"],
                    moved="src/base/Money.luau", moved_feature="src/extra/Feature033.luau", find="Cart.total", cart_extra=-4)
