from base import Project

class Swift(Project):
    name = "swift"
    money, cart_file, main_file = "Sources/Shop/Core/Money.swift", "Sources/Shop/Core/Cart.swift", "Sources/App/main.swift"
    ignored = [".build/", ".index-build/"]
    def feature_path(self, i): return f"Sources/Shop/Features/F{i // 10}/Feature{i:03d}.swift"
    def feature(self, i):
        t = f"/// Feature number {i}.\npublic func {self.run(i)}(amount: Int) -> Int {{\n    var sum = {self.tax}(amount + {i})\n"
        if self.has_cart(i): t += f"    let cart = {self.cart}()\n    cart.add(sum)\n    sum = cart.{self.total}()\n"
        if self.has_previous(i): t += f"    sum += {self.run(i-1)}(amount: amount)\n"
        if i % 2 == 0: t += f"    if {self.fmt}(sum).isEmpty {{ return 0 }}\n"
        return t + f"    sum += doubled({i})\n    return sum\n}}\n\nprivate func doubled(_ level: Int) -> Int {{\n    return level * 2\n}}\n"
    def files(self):
        f = {"Package.swift": '// swift-tools-version:5.9\nimport PackageDescription\n\nlet package = Package(\n    name: "Shop",\n    targets: [\n        .target(name: "Shop"),\n        .executableTarget(name: "App", dependencies: ["Shop"]),\n        .testTarget(name: "ShopTests", dependencies: ["Shop"]),\n    ]\n)\n',
             self.money: f"""/// Adds the tax to a net amount.
func {self.tax}(_ net: Int) -> Int {{
    return net + net / 5
}}

/// Shows an amount to people.
func {self.fmt}(_ amount: Int) -> String {{
    return "\\(amount / 100).\\(amount % 100)"
}}

/// Nobody needs this.
func {self.unused}(_ value: Int) -> Int {{
    return value * 3
}}
""",
             self.cart_file: f"""/// Things that somebody wants to buy.
final class {self.cart} {{
    private var items: [Int] = []

    func add(_ item: Int) {{
        items.append(item)
    }}

    /// The sum with tax.
    func {self.total}() -> Int {{
        var sum = 0
        for item in items {{
            sum += {self.tax}(item)
        }}
        return sum
    }}
}}
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = "import Shop\n\nvar sum = 0\n" + "".join(f"sum += {self.run(i)}(amount: {i})\n" for i in last) + "print(sum)\n"
        f["Tests/ShopTests/MoneyTests.swift"] = f"import XCTest\n\n@testable import Shop\n\nfinal class MoneyTests: XCTestCase {{\n    func testTax() {{\n        XCTAssertEqual({self.tax}(100), 120)\n        XCTAssertEqual({self.fmt}(1234), \"12.34\")\n    }}\n}}\n"
        for i in range(self.n):
            if self.has_test(i):
                f[f"Tests/ShopTests/Feature{i:03d}Tests.swift"] = f"import XCTest\n\n@testable import Shop\n\nfinal class Feature{i:03d}Tests: XCTestCase {{\n    func testFeature() {{\n        XCTAssertGreaterThan({self.run(i)}(amount: 1), 0)\n    }}\n}}\n"
        return f
    def meta(self):
        return dict(extensions=["swift"], sources=130, comment="//", tests=26, tests_of_36=["Tests/ShopTests/Feature036Tests.swift"], can_run_tests=True, breaks_tests=("net / 5", "net / 4"), warms_up=True,
                    wrong=(f"{self.tax}(amount + 35)", f'{self.tax}("x")', "annot convert"), unknown=("doubled(35)", "missing(35)", "missing"), syntax=("", "\nfunc broken( {\n", "xpected"),
                    signature=(f"{self.tax}(_ net: Int)", f"{self.tax}(_ net: Int, _ rate: Int)", "issing argument", 100), edit=("doubled(34)", "doubled(34) + 1"), wrong34=[f"{self.tax}(amount + 34)"],
                    moved="Sources/Shop/Base/Money.swift", moved_feature="Sources/Shop/Extra/Feature033.swift")
