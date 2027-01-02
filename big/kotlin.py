from base import Project

SRC = "src/main/kotlin/shop"
class Kotlin(Project):
    name = "kotlin"
    money, cart_file, main_file = f"{SRC}/core/Money.kt", f"{SRC}/core/Cart.kt", f"{SRC}/Main.kt"
    ignored = ["build/", ".gradle/", ".kotlin/", ".idea/", "bin/"]
    def feature_path(self, i): return f"{SRC}/features/f{i // 10}/Feature{i:03d}.kt"
    def feature(self, i):
        t = f"package shop.features.f{i // 10}\n\n"
        if self.has_cart(i): t += f"import shop.core.{self.cart}\n"
        t += f"import shop.core.{self.tax}\n" + (f"import shop.core.{self.fmt}\n" if i % 2 == 0 else "")
        t += f"\n/** Feature number {i}. */\nfun {self.run(i)}(amount: Int): Int {{\n    var sum = {self.tax}(amount + {i})\n"
        if self.has_cart(i): t += f"    val cart = {self.cart}()\n    cart.add(sum)\n    sum = cart.{self.total}()\n"
        if self.has_previous(i): t += f"    sum += {self.run(i-1)}(amount)\n"
        if i % 2 == 0: t += f"    if ({self.fmt}(sum).isEmpty()) return 0\n"
        return t + f"    sum += doubled({i})\n    return sum\n}}\n\nprivate fun doubled(level: Int): Int = level * 2\n"
    def files(self):
        f = {"settings.gradle.kts": 'rootProject.name = "shop"\n', "build.gradle.kts": 'plugins {\n    kotlin("jvm") version "2.3.21"\n    application\n}\n\nrepositories {\n    mavenCentral()\n}\n\napplication {\n    mainClass = "shop.MainKt"\n}\n',
             "gradle/wrapper/gradle-wrapper.properties": "distributionBase=GRADLE_USER_HOME\ndistributionPath=wrapper/dists\ndistributionUrl=https\\://services.gradle.org/distributions/gradle-9.8.2-bin.zip\nzipStoreBase=GRADLE_USER_HOME\nzipStorePath=wrapper/dists\n",
             self.money: f"""package shop.core

/** Adds the tax to a net amount. */
fun {self.tax}(net: Int): Int {{
    return net + net / 5
}}

/** Shows an amount to people. */
fun {self.fmt}(amount: Int): String {{
    return "${{amount / 100}}.${{amount % 100}}"
}}

/** Nobody needs this. */
fun {self.unused}(value: Int): Int {{
    return value * 3
}}
""",
             self.cart_file: f"""package shop.core

/** Things that somebody wants to buy. */
class {self.cart} {{
    private val items = mutableListOf<Int>()

    fun add(item: Int) {{
        items.add(item)
    }}

    /** The sum with tax. */
    fun {self.total}(): Int = items.sumOf {{ {self.tax}(it) }}
}}
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = "package shop\n\n" + "".join(f"import shop.features.f{i // 10}.{self.run(i)}\n" for i in last) + "\nfun main() {\n    var sum = 0\n" + "".join(f"    sum += {self.run(i)}({i})\n" for i in last) + "    println(sum)\n}\n"
        return f
    def meta(self):
        f31 = self.feature_path(31); line = f"import shop.core.{self.tax}\n"
        return dict(extensions=["kt"], sources=103, comment="//", tests=0, tests_of_36=[], no_run="no tests in the project",
                    wrong=(f"{self.tax}(amount + 35)", f'{self.tax}("x")', "does not conform"), unknown=("doubled(35)", "missing(35)", "missing"), syntax=("", "\nfun broken( {\n", "xpect"),
                    signature=(f"{self.tax}(net: Int)", f"{self.tax}(net: Int, rate: Int)", "rate", 100), edit=("sum += doubled(34)", "sum += doubled(34) + 1"), wrong34=[f"{self.tax}(amount + 34)"],
                    moved=f"{SRC}/base/Money.kt", moved_feature=f"{SRC}/extra/Feature033.kt", warms_up=True, warns_after_move=True,
                    fix={"missing import": dict(file=f31, old=line, new="", expect=rf"import shop\.core\.{self.tax}"),
                         "unused import": dict(file=f31, old=line, new="import shop.core.Cart\n" + line, expect="core.Cart", present=False)})
