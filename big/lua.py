from base import Project

class Lua(Project):
    name = "lua"
    cart = "Cart"
    money, cart_file, main_file = "src/shop/core/money.lua", "src/shop/core/cart.lua", "main.lua"
    def feature_path(self, i): return f"src/shop/features/f{i // 10}/feature_{i:03d}.lua"
    def module(self, i): return f"shop.features.f{i // 10}.feature_{i:03d}"
    def feature(self, i):
        t = 'local money = require("shop.core.money")\n'
        if self.has_cart(i): t += 'local Cart = require("shop.core.cart")\n'
        if self.has_previous(i): t += f'local previous = require("{self.module(i-1)}")\n'
        t += f"\n--- Feature number {i}.\nlocal M = {{}}\n\n---@param level integer\n---@return integer\nlocal function doubled{i:03d}(level)\n  return level * 2\nend\n\n---@param amount integer\n---@return integer\nfunction M.{self.run(i)}(amount)\n  local sum = money.{self.tax}(amount + {i})\n"
        if self.has_cart(i): t += f"  local cart = Cart.new()\n  cart:add(sum)\n  sum = cart:{self.total}()\n"
        if self.has_previous(i): t += f"  sum = sum + previous.{self.run(i-1)}(amount)\n"
        if i % 2 == 0: t += f'  assert(money.{self.fmt}(sum) ~= "")\n'
        return t + f"  sum = sum + doubled{i:03d}({i})\n  return sum\nend\n\nreturn M\n"
    def files(self):
        f = {".luarc.json": '{\n  "runtime.version": "Lua 5.4",\n  "runtime.path": ["?.lua", "src/?.lua"]\n}\n',
             self.money: f"""--- Amounts of money.
local M = {{}}

--- Adds the tax to a net amount.
---@param net integer
---@return integer
function M.{self.tax}(net)
  return net + net // 5
end

--- Shows an amount to people.
---@param amount integer
---@return string
function M.{self.fmt}(amount)
  return string.format("%d.%02d", amount // 100, amount % 100)
end

--- Nobody needs this.
---@param value integer
---@return integer
function M.{self.unused}(value)
  return value * 3
end

return M
""",
             self.cart_file: f"""local money = require("shop.core.money")

--- Things that somebody wants to buy.
---@class {self.cart}
---@field items integer[]
local {self.cart} = {{}}
{self.cart}.__index = {self.cart}

---@return {self.cart}
function {self.cart}.new()
  return setmetatable({{ items = {{}} }}, {self.cart})
end

---@param item integer
function {self.cart}:add(item)
  table.insert(self.items, item)
end

--- The sum with tax.
---@return integer
function {self.cart}:{self.total}()
  local sum = 0
  for _, item in ipairs(self.items) do
    sum = sum + money.{self.tax}(item)
  end
  return sum
end

return {self.cart}
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = 'package.path = "src/?.lua;" .. package.path\n\nlocal sum = 0\n' + "".join(f'sum = sum + require("{self.module(i)}").{self.run(i)}({i})\n' for i in last) + "print(sum)\n"
        f["spec/core/money_spec.lua"] = f'local money = require("shop.core.money")\n\nassert(money.{self.tax}(100) == 120)\nassert(money.{self.fmt}(1234) == "12.34")\n'
        for i in range(self.n):
            if self.has_test(i):
                f[f"spec/features/feature_{i:03d}_spec.lua"] = f'local feature = require("{self.module(i)}")\n\nassert(feature.{self.run(i)}(1) > 0)\n'
        return f
    def meta(self):
        return dict(moved_feature="src/shop/extra/feature_033.lua", extensions=["lua"], sources=129, comment="--", tests=26, tests_of_36=["spec/features/feature_036_spec.lua"], no_run="busted is not there",
                    wrong=(f"{self.tax}(amount + 35)", f"{self.tax}({{}})", "Cannot assign|cannot|type"), unknown=("return sum\n", "return missing\n", "Undefined global .missing"), syntax=("", "\nlocal function broken( then\n", "xpected|issed|nexpected|yntax"),
                    signature=(f"---@param net integer\n---@return integer\nfunction M.{self.tax}(net)", f"---@param net integer\n---@param rate integer\n---@return integer\nfunction M.{self.tax}(net, rate)", "argument", 100), edit=("return sum\n", "return sum + 1\n"), wrong34=[f"{self.tax}(amount + 34)"],
                    moved="src/shop/base/money.lua", find="Cart.total", cart_extra=40)
