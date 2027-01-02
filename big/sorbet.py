from base import Project

T = "# typed: strict\n# frozen_string_literal: true\n\nrequire 'sorbet-runtime'\n"
class Sorbet(Project):
    name = "sorbet"
    tax, fmt, unused = "add_tax", "format_price", "unused_helper"
    money, cart_file, main_file = "lib/shop/core/money.rb", "lib/shop/core/cart.rb", "bin/main.rb"
    ignored = [".ruby-lsp/"]
    def run(self, i): return f"run_{i:03d}"
    def feature_path(self, i): return f"lib/shop/features/f{i // 10}/feature_{i:03d}.rb"
    def feature(self, i):
        t = T + "require_relative '../../core/money'\n"
        if self.has_cart(i): t += "require_relative '../../core/cart'\n"
        if self.has_previous(i): t += f"require_relative 'feature_{i-1:03d}'\n"
        t += f"\nmodule Shop\n  # Feature number {i}.\n  module Feature{i:03d}\n    extend T::Sig\n\n    sig {{ params(amount: Integer).returns(Integer) }}\n    def self.{self.run(i)}(amount)\n      sum = Money.{self.tax}(amount + {i})\n"
        if self.has_cart(i): t += f"      cart = Cart.new\n      cart.add(sum)\n      sum = cart.{self.total}\n"
        if self.has_previous(i): t += f"      sum += Feature{i-1:03d}.{self.run(i-1)}(amount)\n"
        if i % 2 == 0: t += f"      raise 'empty' if Money.{self.fmt}(sum).empty?\n"
        return t + f"      sum + {i * 2}\n    end\n  end\nend\n"
    def files(self):
        f = {"Gemfile": "source 'https://rubygems.org'\n\ngem 'minitest'\ngem 'sorbet-runtime'\n", "Rakefile": "# frozen_string_literal: true\n", "sorbet/config": "--dir\n.\n", "sorbet/rbi/minitest.rbi": "# typed: strict\n\nmodule Minitest\n  class Test\n  end\nend\n",
             self.money: T + f"""
module Shop
  # Amounts of money.
  module Money
    extend T::Sig

    # Adds the tax to a net amount.
    sig {{ params(net: Integer).returns(Integer) }}
    def self.{self.tax}(net)
      net + (net / 5)
    end

    # Shows an amount to people.
    sig {{ params(amount: Integer).returns(String) }}
    def self.{self.fmt}(amount)
      "#{{amount / 100}}.#{{amount % 100}}"
    end

    # Nobody needs this.
    sig {{ params(value: Integer).returns(Integer) }}
    def self.{self.unused}(value)
      value * 3
    end
  end
end
""",
             self.cart_file: T + f"""require_relative 'money'

module Shop
  # Things that somebody wants to buy.
  class Cart
    extend T::Sig

    sig {{ void }}
    def initialize
      @items = T.let([], T::Array[Integer])
    end

    sig {{ params(item: Integer).void }}
    def add(item)
      @items << item
    end

    # The sum with tax.
    sig {{ returns(Integer) }}
    def {self.total}
      sum = 0
      @items.each {{ |item| sum += Money.{self.tax}(item) }}
      sum
    end
  end
end
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = "# typed: true\n# frozen_string_literal: true\n\n" + "".join(f"require_relative '../{self.feature_path(i)[:-3]}'\n" for i in last) + "\nsum = 0\n" + "".join(f"sum += Shop::Feature{i:03d}.{self.run(i)}({i})\n" for i in last) + "puts sum\n"
        f["test/core/money_test.rb"] = f"# typed: false\n# frozen_string_literal: true\n\nrequire 'minitest/autorun'\nrequire_relative '../../lib/shop/core/money'\n\n# Checks the tax.\nclass MoneyTest < Minitest::Test\n  def test_tax\n    assert_equal 120, Shop::Money.{self.tax}(100)\n  end\nend\n"
        for i in range(self.n):
            if self.has_test(i):
                f[f"test/features/feature_{i:03d}_test.rb"] = f"# typed: false\n# frozen_string_literal: true\n\nrequire 'minitest/autorun'\nrequire_relative '../../{self.feature_path(i)[:-3]}'\n\n# Checks feature {i}.\nclass Feature{i:03d}Test < Minitest::Test\n  def test_run\n    assert_operator Shop::Feature{i:03d}.{self.run(i)}(1), :>, 0\n  end\nend\n"
        return f
    def meta(self):
        return dict(moved_feature="lib/shop/extra/feature_033.rb", extensions=["rb"], sources=129, comment="#", tests=26, tests_of_36=["test/features/feature_036_test.rb"], can_run_tests=True, breaks_tests=("net / 5", "net / 4"),
                    wrong=(f"{self.tax}(amount + 35)", f"{self.tax}('x')", "Expected `Integer`"), unknown=("      sum + 70\n", "      missing_thing\n      sum + 70\n", "missing_thing"), syntax=("", "\ndef broken(\n", "xpected|unexpected"),
                    signature=(f"sig {{ params(net: Integer).returns(Integer) }}\n    def self.{self.tax}(net)", f"sig {{ params(net: Integer, rate: Integer).returns(Integer) }}\n    def self.{self.tax}(net, rate)", "Not enough arguments", 100),
                    edit=("      sum + 68\n", "      sum + 69\n"), wrong34=[f"{self.tax}(amount + 34)"], moved="lib/shop/base/money.rb", new_tax="add_vat", no_hover=True, unchecked=1)
