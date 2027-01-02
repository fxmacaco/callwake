from base import Project

class Dart(Project):
    name = "dart"
    money, cart_file, main_file = "lib/src/core/money.dart", "lib/src/core/cart.dart", "bin/shop.dart"
    ignored = [".dart_tool/", "pubspec.lock"]
    def feature_path(self, i): return f"lib/src/features/f{i // 10}/feature_{i:03d}.dart"
    def feature(self, i):
        t = "import '../../core/money.dart';\n"
        if self.has_cart(i): t += "import '../../core/cart.dart';\n"
        if self.has_previous(i): t += f"import 'feature_{i-1:03d}.dart';\n"
        t += f"\n/// Feature number {i}.\nint {self.run(i)}(int amount) {{\n"
        t += f"  var sum = {self.tax}(amount + {i});\n"
        if self.has_cart(i): t += f"  final cart = {self.cart}();\n  cart.add(sum);\n  sum = cart.{self.total}();\n"
        if self.has_previous(i): t += f"  sum += {self.run(i-1)}(amount);\n"
        if i % 2 == 0: t += f"  assert({self.fmt}(sum).isNotEmpty);\n"
        t += f"  sum += level{i:03d}();\n"
        return t + "  return sum;\n}\n\n" + f"class Settings{i:03d} {{\n  final int level;\n  const Settings{i:03d}(this.level);\n  int doubled() => level * 2;\n}}\n\nint level{i:03d}() => const Settings{i:03d}({i}).doubled();\n"
    def files(self):
        f = {"pubspec.yaml": "name: shop\nenvironment:\n  sdk: ^3.0.0\n",
             "analysis_options.yaml": "analyzer:\n  language:\n    strict-casts: true\n",
             self.money: f"""/// Adds the tax to a net amount.
int {self.tax}(int net) {{
  return net + net ~/ 5;
}}

/// Shows an amount to people.
String {self.fmt}(int amount) => '${{amount ~/ 100}}.${{amount % 100}}';

/// Nobody needs this.
int {self.unused}(int value) {{
  return value * 3;
}}
""",
             self.cart_file: f"""import 'money.dart';

/// Things that somebody wants to buy.
class {self.cart} {{
  final List<int> _items = [];

  void add(int item) => _items.add(item);

  /// The sum with tax.
  int {self.total}() {{
    var sum = 0;
    for (final item in _items) {{
      sum += {self.tax}(item);
    }}
    return sum;
  }}
}}
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        path = lambda i: self.feature_path(i)[4:]
        f[self.main_file] = "".join(f"import 'package:shop/{path(i)}';\n" for i in last + [0]) + "\nvoid main() {\n  var sum = level000();\n" + "".join(f"  sum += {self.run(i)}({i});\n" for i in last) + "  print(sum);\n}\n"
        f["lib/shop.dart"] = f"export 'src/core/cart.dart';\nexport 'src/core/money.dart' show {self.fmt};\n"
        f["test/core/money_test.dart"] = f"import 'package:shop/src/core/money.dart';\n\nvoid main() {{\n  if ({self.tax}(100) != 120) throw 'wrong';\n  if ({self.fmt}(1234) != '12.34') throw 'wrong';\n}}\n"
        for i in range(self.n):
            if self.has_test(i):
                f[f"test/features/feature_{i:03d}_test.dart"] = f"import 'package:shop/{path(i)}';\n\nvoid main() {{\n  if ({self.run(i)}(1) < 0) throw 'wrong';\n  if (level{i:03d}() != {i*2}) throw 'wrong';\n}}\n"
        return f
    def meta(self):
        return dict(orphan=("lib/src/orphan.dart", "int nobody() => 1;\n"), extensions=["dart"], sources=130, comment="//", tests=26, tests_of_36=["test/features/feature_036_test.dart"], no_run="package:test is not downloaded",
                    wrong=(f"{self.tax}(amount + 35)", f"{self.tax}('x')", "can't be assigned to the parameter type"), unknown=("return sum;", "return missing;", "Undefined name 'missing'"), syntax=("", "\nint broken( {\n", "Expected"),
                    signature=(f"int {self.tax}(int net)", f"int {self.tax}(int net, int rate)", "positional argument", 100), edit=("return sum;", "return sum + 1;"), wrong34=[f"{self.tax}(amount + 34)"],
                    moved="lib/src/base/money.dart", moved_feature="lib/src/extra/feature_033.dart",
                    fix={"missing import": dict(file=self.feature_path(31), old="import '../../core/money.dart';\n", new="", expect="import '[^']*core/money.dart'"),
                         "unused import": dict(file=self.feature_path(31), old="", new="import 'dart:io';\n", expect="dart:io", present=False)})
