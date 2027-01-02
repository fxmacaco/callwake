from base import Project

SRC = "src/main/scala/shop"
class Scala(Project):
    name = "scala"
    money, cart_file, main_file = f"{SRC}/core/Money.scala", f"{SRC}/core/Cart.scala", f"{SRC}/Main.scala"
    ignored = [".metals/", ".bloop/", ".bsp/", "target/", "project/metals.sbt", "project/project/", "project/target/", "tools/target/", ".scalafmt.conf"]
    def feature_path(self, i): return f"{SRC}/features/f{i // 10}/Feature{i:03d}.scala"
    def feature(self, i):
        t = f"package shop.features.f{i // 10}\n\nimport shop.core.Money\n"
        if self.has_cart(i): t += "import shop.core.Cart\n"
        t += f"\n/** Feature number {i}. */\nobject Feature{i:03d}:\n  def {self.run(i)}(amount: Int): Int =\n    var sum = Money.{self.tax}(amount + {i})\n"
        if self.has_cart(i): t += f"    val cart = Cart()\n    cart.add(sum)\n    sum = cart.{self.total}\n"
        if self.has_previous(i): t += f"    sum += Feature{i-1:03d}.{self.run(i-1)}(amount)\n"
        if i % 2 == 0: t += f'    require(Money.{self.fmt}(sum).nonEmpty)\n'
        return t + f"    sum + doubled({i})\n\n  private def doubled(level: Int): Int = level * 2\n"
    def files(self):
        f = {"build.sbt": 'ThisBuild / scalaVersion := "3.3.7"\nlazy val root = (project in file(".")).settings(name := "shop", libraryDependencies += "org.scalameta" %% "munit" % "1.3.7" % Test)\nlazy val tools = (project in file("tools")).dependsOn(root)\n', "project/build.properties": "sbt.version=1.13.2\n",
             self.money: f"""package shop.core

/** Amounts of money. */
object Money:
  /** Adds the tax to a net amount. */
  def {self.tax}(net: Int): Int =
    net + net / 5

  /** Shows an amount to people. */
  def {self.fmt}(amount: Int): String =
    f"${{amount / 100}}%d.${{amount % 100}}%02d"

  /** Nobody needs this. */
  def {self.unused}(value: Int): Int =
    value * 3
""",
             self.cart_file: f"""package shop.core

/** Things that somebody wants to buy. */
final class {self.cart}:
  private val items = scala.collection.mutable.ListBuffer.empty[Int]

  def add(item: Int): Unit = items += item

  /** The sum with tax. */
  def {self.total}: Int = items.map(Money.{self.tax}).sum
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        f["tools/src/main/scala/shop/tools/Report.scala"] = f'package shop.tools\n\nimport shop.core.Money\n\n/** In another part of the build. */\nobject Report:\n  def line(amount: Int): String = Money.{self.fmt}(Money.{self.tax}(amount))\n\n@main def showReport(): Unit = println(Report.line(100))\n'
        last = self.last_ones()
        f[self.main_file] = "package shop\n\n" + "".join(f"import shop.features.f{i // 10}.Feature{i:03d}\n" for i in last) + "\n@main def start(): Unit =\n  var sum = 0\n" + "".join(f"  sum += Feature{i:03d}.{self.run(i)}({i})\n" for i in last) + "  println(sum)\n"
        test = "src/test/scala/shop"
        f[f"{test}/core/MoneyTest.scala"] = f'package shop.core\n\nclass MoneyTest extends munit.FunSuite:\n  test("adds the tax") {{\n    assertEquals(Money.{self.tax}(100), 120)\n    assertEquals(Money.{self.fmt}(1234), "12.34")\n  }}\n'
        for i in range(self.n):
            if self.has_test(i):
                f[f"{test}/features/Feature{i:03d}Test.scala"] = f"package shop.features\n\nimport shop.features.f{i // 10}.Feature{i:03d}\n\nclass Feature{i:03d}Test extends munit.FunSuite:\n  test(\"runs\") {{\n    assert(Feature{i:03d}.{self.run(i)}(1) > 0)\n  }}\n"
        return f
    def meta(self):
        return dict(extensions=["scala"], sources=130, comment="//", tests=26, tests_of_36=["src/test/scala/shop/features/Feature036Test.scala"], can_run_tests=True, breaks_tests=("net / 5", "net / 4"),
                    wrong=(f"{self.tax}(amount + 35)", f'{self.tax}("x")', "Required: Int|type mismatch"), unknown=("    sum + doubled(35)", "    sum + missing(35)", "missing"), syntax=("", "\n  def broken( = 1\n", "expected|xpected"),
                    signature=(f"{self.tax}(net: Int): Int", f"{self.tax}(net: Int, rate: Int): Int", "issing argument|rate", 100), edit=("sum + doubled(34)", "sum + doubled(34) + 1"), wrong34=[f"{self.tax}(amount + 34)"],
                    moved=f"{SRC}/base/Money.scala", moved_feature=f"{SRC}/extra/Feature033.scala", warms_up=True,
                    fix={"missing import": dict(file=self.feature_path(31), old="import shop.core.Money\n", new="", expect=r"import shop\.core\.Money")})
