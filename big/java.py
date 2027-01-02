from base import Project

SRC = "src/main/java/shop"

class Java(Project):
    name = "java"
    n = 300
    money, cart_file, main_file = f"{SRC}/core/Money.java", f"{SRC}/core/Cart.java", f"{SRC}/Main.java"
    ignored = ["build/", ".gradle/", "bin/"]
    def run(self, i): return f"run{i:03d}"
    def package(self, i): return f"shop.features.f{i // 10:02d}"
    def feature_path(self, i): return f"{SRC}/features/f{i // 10:02d}/Feature{i:03d}.java"
    def feature(self, i):
        t = f"package {self.package(i)};\n\nimport shop.core.Money;\n"
        if self.has_cart(i): t += "import shop.core.Cart;\n"
        t += f"\n/** Feature number {i}. */\npublic final class Feature{i:03d} {{\n    private final int level;\n\n    public Feature{i:03d}(int level) {{\n        this.level = level;\n    }}\n\n"
        t += f"    public int level() {{\n        return level * 2;\n    }}\n\n    public static int {self.run(i)}(int amount) {{\n        int sum = Money.{self.tax}(amount + {i});\n"
        if self.has_cart(i): t += f"        Cart cart = new Cart();\n        cart.add(sum);\n        sum = cart.{self.total}();\n"
        if self.has_previous(i): t += f"        sum += Feature{i-1:03d}.{self.run(i-1)}(amount);\n"
        if i % 2 == 0: t += f"        assert !Money.{self.fmt}(sum).isEmpty();\n"
        return t + "        return sum;\n    }\n}\n"
    def files(self):
        f = {"settings.gradle": "rootProject.name = 'shop'\n", "build.gradle": "plugins {\n    id 'application'\n}\n\napplication {\n    mainClass = 'shop.Main'\n}\n",
             "gradle/wrapper/gradle-wrapper.properties": "distributionBase=GRADLE_USER_HOME\ndistributionPath=wrapper/dists\ndistributionUrl=https\\://services.gradle.org/distributions/gradle-9.8.2-bin.zip\nzipStoreBase=GRADLE_USER_HOME\nzipStorePath=wrapper/dists\n",
             self.money: f"""package shop.core;

/** Amounts of money. */
public final class Money {{
    private Money() {{
    }}

    /** Adds the tax to a net amount. */
    public static int {self.tax}(int net) {{
        return net + net / 5;
    }}

    /** Shows an amount to people. */
    public static String {self.fmt}(int amount) {{
        return amount / 100 + "." + amount % 100;
    }}

    /** Nobody needs this. */
    public static int {self.unused}(int value) {{
        return value * 3;
    }}
}}
""",
             self.cart_file: f"""package shop.core;

import java.util.ArrayList;
import java.util.List;

/** Things that somebody wants to buy. */
public class {self.cart} {{
    private final List<Integer> items = new ArrayList<>();

    public void add(int item) {{
        items.add(item);
    }}

    /** The sum with tax. */
    public int {self.total}() {{
        int sum = 0;
        for (int item : items) {{
            sum += Money.{self.tax}(item);
        }}
        return sum;
    }}
}}
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = "package shop;\n\n" + "".join(f"import {self.package(i)}.Feature{i:03d};\n" for i in last) + "\npublic class Main {\n    public static void main(String[] args) {\n        int sum = 0;\n" + "".join(f"        sum += Feature{i:03d}.{self.run(i)}({i});\n" for i in last) + "        System.out.println(sum);\n    }\n}\n"
        return f
    def meta(self):
        f31 = self.feature_path(31); money = "import shop.core.Money;\n"
        return dict(extensions=["java"], sources=303, comment="//", tests=0, tests_of_36=[], no_run="no tests in the project",
                    wrong=(f"{self.tax}(amount + 35)", f'{self.tax}("x")', "not applicable"), unknown=("return sum;", "return missing;", "missing"), syntax=("", "\npublic void broken( {\n", "."),
                    signature=(f"{self.tax}(int net)", f"{self.tax}(int net, int rate)", "not applicable", 300), edit=("        return sum;\n", "        return sum + 1;\n"), wrong34=[f"{self.tax}(amount + 34)"],
                    moved=f"{SRC}/base/Money.java", moved_feature=f"{SRC}/extra/Feature033.java", warms_up=True,
                    fix={"missing import": dict(file=f31, old=money, new="", expect=r"import shop\.core\.Money;"),
                         "unused import": dict(file=f31, old=money, new=money + "import shop.core.Cart;\n", expect="core.Cart", present=False)})
