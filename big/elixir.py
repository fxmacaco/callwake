from base import Project

class Elixir(Project):
    name = "elixir"
    tax, fmt, unused, cart = "add_tax", "format_price", "unused_helper", "Cart"
    money, cart_file, main_file = "lib/shop/core/money.ex", "lib/shop/core/cart.ex", "lib/shop.ex"
    ignored = ["_build/", "deps/", ".expert/", ".elixir_ls/"]
    def run(self, i): return f"run_{i:03d}"
    def feature_path(self, i): return f"lib/shop/features/f{i // 10}/feature_{i:03d}.ex"
    def module(self, i): return f"Shop.Features.F{i // 10}.Feature{i:03d}"
    def feature(self, i):
        t = f'defmodule {self.module(i)} do\n  @moduledoc "Feature number {i}."\n\n  alias Shop.Core.Money\n'
        if self.has_cart(i): t = t.replace("  alias Shop.Core.Money\n", "  alias Shop.Core.Cart\n  alias Shop.Core.Money\n")
        if self.has_previous(i): t += f"  alias {self.module(i-1)}\n"
        t += f"\n  def {self.run(i)}(amount) do\n    sum = Money.{self.tax}(amount + {i})\n"
        if self.has_cart(i): t += f"    sum = Cart.new() |> Cart.add(sum) |> Cart.{self.total}()\n"
        if self.has_previous(i): t += f"    sum = sum + Feature{i-1:03d}.{self.run(i-1)}(amount)\n"
        if i % 2 == 0: t += f'    "" != Money.{self.fmt}(sum) || raise "empty"\n'
        return t + f"    sum + doubled({i})\n  end\n\n  defp doubled(level), do: level * 2\nend\n"
    def files(self):
        f = {"mix.exs": 'defmodule Shop.MixProject do\n  use Mix.Project\n\n  def project do\n    [app: :shop, version: "0.1.0", elixir: "~> 1.18", deps: []]\n  end\n\n  def application, do: [extra_applications: [:logger]]\nend\n',
             ".formatter.exs": '[inputs: ["{mix,.formatter}.exs", "{config,lib,test}/**/*.{ex,exs}"]]\n',
             self.money: f"""defmodule Shop.Core.Money do
  @moduledoc "Amounts of money."

  @doc "Adds the tax to a net amount."
  @spec {self.tax}(integer()) :: integer()
  def {self.tax}(net) when is_integer(net) do
    net + div(net, 5)
  end

  @doc "Shows an amount to people."
  @spec {self.fmt}(integer()) :: String.t()
  def {self.fmt}(amount) do
    "#{{div(amount, 100)}}.#{{rem(amount, 100)}}"
  end

  @doc "Nobody needs this."
  @spec {self.unused}(integer()) :: integer()
  def {self.unused}(value) do
    value * 3
  end
end
""",
             self.cart_file: f"""defmodule Shop.Core.Cart do
  @moduledoc "Things that somebody wants to buy."

  alias Shop.Core.Money

  defstruct items: []

  def new, do: %__MODULE__{{}}

  def add(%__MODULE__{{items: items}} = cart, item), do: %{{cart | items: [item | items]}}

  @doc "The sum with tax."
  def {self.total}(%__MODULE__{{items: items}}) do
    Enum.reduce(items, 0, fn item, sum -> sum + Money.{self.tax}(item) end)
  end
end
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = 'defmodule Shop do\n  @moduledoc "Where it starts."\n\n' + "".join(f"  alias {self.module(i)}\n" for i in last) + "\n  def main do\n    sum = 0\n" + "".join(f"    sum = sum + Feature{i:03d}.{self.run(i)}({i})\n" for i in last) + "    IO.puts(sum)\n  end\nend\n"
        f["test/test_helper.exs"] = "ExUnit.start()\n"
        f["test/shop/core/money_test.exs"] = f'defmodule Shop.Core.MoneyTest do\n  use ExUnit.Case, async: true\n\n  alias Shop.Core.Money\n\n  test "tax" do\n    assert Money.{self.tax}(100) == 120\n    assert Money.{self.fmt}(1234) == "12.34"\n  end\nend\n'
        for i in range(self.n):
            if self.has_test(i):
                f[f"test/shop/features/feature_{i:03d}_test.exs"] = f'defmodule {self.module(i)}Test do\n  use ExUnit.Case, async: true\n\n  alias {self.module(i)}\n\n  test "run" do\n    assert Feature{i:03d}.{self.run(i)}(1) > 0\n  end\nend\n'
        return f
    def meta(self):
        return dict(extensions=["ex", "exs"], sources=132, comment="#", tests=26, tests_of_36=["test/shop/features/feature_036_test.exs"], can_run_tests=True, breaks_tests=("div(net, 5)", "div(net, 4)"), warms_up=True,
                    wrong=(f"Money.{self.tax}(amount + 35)", f'Money.{self.tax}("x")', "incompatible types"), unknown=("    sum + doubled(35)", "    missing + doubled(35)", 'undefined variable "missing"'), syntax=("", "\ndefmodule Broken do\n  def a( do\nend\n", "yntax|nexpected|issing"),
                    signature=(f"  @spec {self.tax}(integer()) :: integer()\n  def {self.tax}(net)", f"  @spec {self.tax}(integer(), integer()) :: integer()\n  def {self.tax}(net, _rate)", f"{self.tax}/1", 100), edit=("    sum + doubled(34)", "    sum + doubled(34) + 1"), wrong34=[f"Money.{self.tax}(amount + 34)"],
                    moved="lib/shop/base/money.ex", moved_feature="lib/shop/extra/feature_033.ex", new_tax="add_vat", tax_extra=1, cart_extra=-3, expect={"rename": "cannot rename|does not support"}, find="Shop.Core.Cart.total")
