from base import Project

class Php(Project):
    name = "php"
    money, cart_file, main_file = "src/Core/Money.php", "src/Core/Cart.php", "bin/shop.php"
    ignored = ["vendor/"]
    def feature_path(self, i): return f"src/Features/F{i // 10}/Feature{i:03d}.php"
    def ns(self, i): return f"Shop\\Features\\F{i // 10}"
    def feature(self, i):
        uses = ["Shop\\Core\\Money"] + (["Shop\\Core\\Cart"] if self.has_cart(i) else [])
        t = f"<?php\n\ndeclare(strict_types=1);\n\nnamespace {self.ns(i)};\n\n" + "".join(f"use {u};\n" for u in sorted(uses))
        t += f"\n/** Feature number {i}. */\nfinal class Feature{i:03d}\n{{\n    public function __construct(private readonly int $level)\n    {{\n    }}\n\n    public function level{i:03d}(): int\n    {{\n        return $this->level * 2;\n    }}\n\n"
        t += f"    public static function {self.run(i)}(int $amount): int\n    {{\n        $sum = Money::{self.tax}($amount + {i});\n"
        if self.has_cart(i): t += f"        $cart = new Cart();\n        $cart->add($sum);\n        $sum = $cart->{self.total}();\n"
        if self.has_previous(i): t += f"        $sum += Feature{i-1:03d}::{self.run(i-1)}($amount);\n"
        if i % 2 == 0: t += f"        assert(Money::{self.fmt}($sum) !== '');\n"
        return t + f"        $sum += (new self({i}))->level{i:03d}();\n        return $sum;\n    }}\n}}\n"
    def files(self):
        f = {"composer.json": '{\n    "name": "shop/shop",\n    "autoload": { "psr-4": { "Shop\\\\": "src/" } },\n    "autoload-dev": { "psr-4": { "Shop\\\\Tests\\\\": "tests/" } },\n    "require": { "php": ">=8.2" }\n}\n',
             self.money: f"""<?php

declare(strict_types=1);

namespace Shop\\Core;

/** Amounts of money. */
final class Money
{{
    /** Adds the tax to a net amount. */
    public static function {self.tax}(int $net): int
    {{
        return $net + intdiv($net, 5);
    }}

    /** Shows an amount to people. */
    public static function {self.fmt}(int $amount): string
    {{
        return intdiv($amount, 100) . '.' . ($amount % 100);
    }}

    /** Nobody needs this. */
    public static function {self.unused}(int $value): int
    {{
        return $value * 3;
    }}
}}
""",
             self.cart_file: f"""<?php

declare(strict_types=1);

namespace Shop\\Core;

/** Things that somebody wants to buy. */
final class {self.cart}
{{
    /** @var list<int> */
    private array $items = [];

    public function add(int $item): void
    {{
        $this->items[] = $item;
    }}

    /** The sum with tax. */
    public function {self.total}(): int
    {{
        $sum = 0;
        foreach ($this->items as $item) {{
            $sum += Money::{self.tax}($item);
        }}
        return $sum;
    }}
}}
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = "<?php\n\ndeclare(strict_types=1);\n\nrequire __DIR__ . '/../vendor/autoload.php';\n\n" + "".join(f"use {self.ns(i)}\\Feature{i:03d};\n" for i in last) + "\n$sum = 0;\n" + "".join(f"$sum += Feature{i:03d}::{self.run(i)}({i});\n" for i in last) + "echo $sum, PHP_EOL;\n"
        f["tests/Core/MoneyTest.php"] = f"<?php\n\ndeclare(strict_types=1);\n\nnamespace Shop\\Tests\\Core;\n\nuse Shop\\Core\\Money;\n\nfinal class MoneyTest\n{{\n    public function testTax(): void\n    {{\n        assert(Money::{self.tax}(100) === 120);\n        assert(Money::{self.fmt}(1234) === '12.34');\n    }}\n}}\n"
        for i in range(self.n):
            if self.has_test(i):
                f[f"tests/Features/Feature{i:03d}Test.php"] = f"<?php\n\ndeclare(strict_types=1);\n\nnamespace Shop\\Tests\\Features;\n\nuse {self.ns(i)}\\Feature{i:03d};\n\nfinal class Feature{i:03d}Test\n{{\n    public function testRun(): void\n    {{\n        assert(Feature{i:03d}::{self.run(i)}(1) > 0);\n    }}\n}}\n"
        return f
    def meta(self):
        return dict(extensions=["php"], sources=129, comment="//", tests=26, tests_of_36=["tests/Features/Feature036Test.php"], no_run="PHPUnit is not there",
                    wrong=(f"{self.tax}($amount + 35)", f"{self.tax}('x')", "string|int"), unknown=("return $sum;", "return Missing::of($sum);", "Missing"), syntax=("", "\nfunction broken( {\n", "yntax|nexpected|xpected"),
                    signature=(f"function {self.tax}(int $net)", f"function {self.tax}(int $net, int $rate)", "argument", 100), edit=("return $sum;", "return $sum + 1;"), wrong34=[f"{self.tax}($amount + 34)"],
                    moved="src/Base/Money.php", moved_feature="src/Extra/Feature033.php", no_hover=True,
                    fix={"missing import": dict(file=self.feature_path(31), old="use Shop\\Core\\Money;\n", new="", expect=r"use Shop\\Core\\Money;"),
                         "unused import": dict(file=self.feature_path(31), old="use Shop\\Core\\Money;\n", new="use Shop\\Core\\Money;\nuse Shop\\Core\\Cart;\n", expect=r"Core\\Cart", present=False)})
