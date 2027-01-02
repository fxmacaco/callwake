from base import Project

class Ruby(Project):
    name = "ruby"
    tax, fmt, unused = "add_tax", "format_price", "unused_helper"
    money, cart_file, main_file = "lib/shop/core/money.rb", "lib/shop/core/cart.rb", "bin/main.rb"
    ignored = [".ruby-lsp/"]
    def run(self, i): return f"run_{i:03d}"
    def feature_path(self, i): return f"lib/shop/features/f{i // 10}/feature_{i:03d}.rb"
    def feature(self, i):
        t = "# frozen_string_literal: true\n\nrequire_relative '../../core/money'\n"
        if self.has_cart(i): t += "require_relative '../../core/cart'\n"
        if self.has_previous(i): t += f"require_relative 'feature_{i-1:03d}'\n"
        t += f"\nmodule Shop\n  # Feature number {i}.\n  module Feature{i:03d}\n    def self.{self.run(i)}(amount)\n      sum = Money.{self.tax}(amount + {i})\n"
        if self.has_cart(i): t += f"      cart = Cart.new\n      cart.add(sum)\n      sum = cart.{self.total}\n"
        if self.has_previous(i): t += f"      sum += Feature{i-1:03d}.{self.run(i-1)}(amount)\n"
        if i % 2 == 0: t += f"      raise 'empty' if Money.{self.fmt}(sum).empty?\n"
        return t + f"      sum + {i * 2}\n    end\n  end\nend\n"
    def files(self):
        f = {"Gemfile": "source 'https://rubygems.org'\n\ngem 'minitest'\ngem 'rubocop'\n", "Gemfile.lock": open(__file__.rsplit("ruby.py", 1)[0] + "ruby.lock", encoding="utf-8").read(), "Rakefile": "# frozen_string_literal: true\n", ".rubocop.yml": "AllCops:\n  NewCops: disable\n  SuggestExtensions: false\nLayout/EndOfLine:\n  EnforcedStyle: lf\nNaming/VariableNumber:\n  Enabled: false\nLayout/EmptyLineAfterGuardClause:\n  Enabled: false\n",
             self.money: f"""# frozen_string_literal: true

module Shop
  # Amounts of money.
  module Money
    # Adds the tax to a net amount.
    def self.{self.tax}(net)
      net + (net / 5)
    end

    # Shows an amount to people.
    def self.{self.fmt}(amount)
      format('%<units>d.%<cents>02d', units: amount / 100, cents: amount % 100)
    end

    # Nobody needs this.
    def self.{self.unused}(value)
      value * 3
    end
  end
end
""",
             self.cart_file: f"""# frozen_string_literal: true

require_relative 'money'

module Shop
  # Things that somebody wants to buy.
  class Cart
    def initialize
      @items = []
    end

    def add(item)
      @items << item
    end

    # The sum with tax.
    def {self.total}
      @items.sum {{ |item| Money.{self.tax}(item) }}
    end
  end
end
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = "# frozen_string_literal: true\n\n" + "".join(f"require_relative '../{self.feature_path(i)[:-3]}'\n" for i in last) + "\nsum = 0\n" + "".join(f"sum += Shop::Feature{i:03d}.{self.run(i)}({i})\n" for i in last) + "puts sum\n"
        f["test/core/money_test.rb"] = f"# frozen_string_literal: true\n\nrequire 'minitest/autorun'\nrequire_relative '../../lib/shop/core/money'\n\n# Checks the tax.\nclass MoneyTest < Minitest::Test\n  def test_tax\n    assert_equal 120, Shop::Money.{self.tax}(100)\n    assert_equal '12.34', Shop::Money.{self.fmt}(1234)\n  end\nend\n"
        for i in range(self.n):
            if self.has_test(i):
                f[f"test/features/feature_{i:03d}_test.rb"] = f"# frozen_string_literal: true\n\nrequire 'minitest/autorun'\nrequire_relative '../../{self.feature_path(i)[:-3]}'\n\n# Checks feature {i}.\nclass Feature{i:03d}Test < Minitest::Test\n  def test_run\n    assert_operator Shop::Feature{i:03d}.{self.run(i)}(1), :>, 0\n  end\nend\n"
        return f
    def meta(self):
        return dict(moved_feature="lib/shop/extra/feature_033.rb", extensions=["rb"], sources=129, comment="#", tests=26, tests_of_36=["test/features/feature_036_test.rb"], can_run_tests=True, breaks_tests=("net / 5", "net / 4"),
                    syntax=("", "\ndef broken(\n", "xpected|unexpected"), cases={"style": ("      sum + 70\n", "      unneeded = 1\n      sum + 70\n", "Useless assignment")},
                    edit=("      sum + 68\n", "      sum + 69\n"), moved="lib/shop/base/money.rb", expect={"rename": "cannot|only|not"}, new_tax="add_vat", no_hover=True, rename_type=("Shop::Cart", "Basket"))
