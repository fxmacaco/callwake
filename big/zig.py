from base import Project

class Zig(Project):
    name = "zig"
    money, cart_file, main_file = "src/core/money.zig", "src/core/cart.zig", "src/main.zig"
    ignored = [".zig-cache/", "zig-out/"]
    def feature_path(self, i): return f"src/features/f{i // 10}/feature_{i:03d}.zig"
    def test_path(self, i): return f"src/features/f{i // 10}/feature_{i:03d}_test.zig"
    def feature(self, i):
        t = 'const money = @import("../../core/money.zig");\n'
        if self.has_cart(i): t += 'const Cart = @import("../../core/cart.zig").Cart;\n'
        if self.has_previous(i): t += f'const previous = @import("feature_{i-1:03d}.zig");\n'
        t += f"\n/// Feature number {i}.\npub fn {self.run(i)}(amount: i64) i64 {{\n    var sum = money.{self.tax}(amount + {i});\n"
        if self.has_cart(i): t += f"    var cart = Cart{{}};\n    cart.add(sum);\n    sum = cart.{self.total}();\n"
        if self.has_previous(i): t += f"    sum += previous.{self.run(i-1)}(amount);\n"
        if i % 2 == 0: t += f"    var buffer: [32]u8 = undefined;\n    if (money.{self.fmt}(&buffer, sum).len == 0) return 0;\n"
        return t + f"    sum += doubled({i});\n    return sum;\n}}\n\nfn doubled(level: i64) i64 {{\n    return level * 2;\n}}\n"
    def files(self):
        f = {"build.zig": """const std = @import("std");

pub fn build(b: *std.Build) void {
    const target = b.standardTargetOptions(.{});
    const optimize = b.standardOptimizeOption(.{});
    const exe = b.addExecutable(.{
        .name = "shop",
        .root_module = b.createModule(.{ .root_source_file = b.path("src/main.zig"), .target = target, .optimize = optimize }),
    });
    b.installArtifact(exe);
    const tests = b.addTest(.{
        .root_module = b.createModule(.{ .root_source_file = b.path("src/tests.zig"), .target = target, .optimize = optimize }),
    });
    const run_tests = b.addRunArtifact(tests);
    b.step("test", "Run the tests").dependOn(&run_tests.step);
}
""",
             self.money: f"""//! Amounts of money.
const std = @import("std");

/// Adds the tax to a net amount.
pub fn {self.tax}(net: i64) i64 {{
    return net + @divTrunc(net, 5);
}}

/// Shows an amount to people.
pub fn {self.fmt}(buffer: []u8, amount: i64) []const u8 {{
    const cents: u64 = @intCast(@mod(amount, 100));
    return std.fmt.bufPrint(buffer, "{{d}}.{{d:0>2}}", .{{ @divTrunc(amount, 100), cents }}) catch "";
}}

/// Nobody needs this.
pub fn {self.unused}(value: i64) i64 {{
    return value * 3;
}}
""",
             self.cart_file: f"""const money = @import("money.zig");

/// Things that somebody wants to buy.
pub const {self.cart} = struct {{
    items: [8]i64 = undefined,
    len: usize = 0,

    pub fn add(self: *{self.cart}, item: i64) void {{
        self.items[self.len] = item;
        self.len += 1;
    }}

    /// The sum with tax.
    pub fn {self.total}(self: {self.cart}) i64 {{
        var sum: i64 = 0;
        for (self.items[0..self.len]) |item| sum += money.{self.tax}(item);
        return sum;
    }}
}};
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = 'const std = @import("std");\n' + "".join(f'const feature_{i:03d} = @import("{self.feature_path(i)[4:]}");\n' for i in last) + "\npub fn main() void {\n    var sum: i64 = 0;\n" + "".join(f"    sum += feature_{i:03d}.{self.run(i)}({i});\n" for i in last) + '    std.debug.print("{d}\\n", .{sum});\n}\n'
        f["src/core/money_test.zig"] = f'const std = @import("std");\nconst money = @import("money.zig");\n\ntest "tax" {{\n    var buffer: [32]u8 = undefined;\n    try std.testing.expectEqual(@as(i64, 120), money.{self.tax}(100));\n    try std.testing.expectEqualStrings("12.34", money.{self.fmt}(&buffer, 1234));\n}}\n'
        tests = ["core/money_test.zig"]
        for i in range(self.n):
            if self.has_test(i):
                f[self.test_path(i)] = f'const std = @import("std");\nconst feature = @import("feature_{i:03d}.zig");\n\ntest "run" {{\n    try std.testing.expect(feature.{self.run(i)}(1) > 0);\n}}\n'
                tests.append(self.test_path(i)[4:])
        f["src/tests.zig"] = "test {\n" + "".join(f'    _ = @import("{t}");\n' for t in tests) + "}\n"
        return f
    def meta(self):
        return dict(orphan=("src/orphan.zig", "pub const nobody = 1;\n"), moved_feature="src/extra/feature_033.zig", extensions=["zig"], sources=131, comment="//", tests=26, tests_of_36=[self.test_path(36), "src/tests.zig"], can_run_tests=True, breaks_tests=("@divTrunc(net, 5)", "@divTrunc(net, 4)"),
                    wrong=(f"{self.tax}(amount + 35)", f'{self.tax}("x")', "expected type 'i64'"), unknown=("sum += doubled(35)", "sum += missing(35)", "undeclared identifier 'missing'"), syntax=("", "\nfn broken( {\n", "expected"),
                    signature=(f"{self.tax}(net: i64) i64 {{", f"{self.tax}(net: i64, _: i64) i64 {{", "expected 2 argument", 100), edit=("sum += doubled(34)", "sum += doubled(34) + 1"), wrong34=[f"{self.tax}(amount + 34)"],
                    moved="src/base/money.zig")
