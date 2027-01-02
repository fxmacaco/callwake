from base import Project

class CSharp(Project):
    name = "csharp"
    tax, fmt, unused, total = "AddTax", "FormatPrice", "UnusedHelper", "Total"
    money, cart_file, main_file = "Shop/Core/Money.cs", "Shop/Core/Cart.cs", "App/Program.cs"
    ignored = ["bin/", "obj/"]
    def run(self, i): return f"Run{i:03d}"
    def feature_path(self, i): return f"Shop/Features/F{i // 10}/Feature{i:03d}.cs"
    def feature(self, i):
        t = f"using Shop.Core;\n\nnamespace Shop.Features.F{i // 10};\n\n/// <summary>Feature number {i}.</summary>\npublic static class Feature{i:03d}\n{{\n    public static int {self.run(i)}(int amount)\n    {{\n        var sum = Money.{self.tax}(amount + {i});\n"
        if self.has_cart(i): t += f"        var cart = new {self.cart}();\n        cart.Add(sum);\n        sum = cart.{self.total}();\n"
        if self.has_previous(i): t += f"        sum += Feature{i-1:03d}.{self.run(i-1)}(amount);\n"
        if i % 2 == 0: t += f"        if (Money.{self.fmt}(sum).Length == 0) return 0;\n"
        return t + f"        return sum + Doubled({i});\n    }}\n\n    private static int Doubled(int level) => level * 2;\n}}\n"
    def files(self):
        project = lambda more="", group="": f'<Project Sdk="Microsoft.NET.Sdk">\n  <PropertyGroup>\n    <TargetFramework>net10.0</TargetFramework>\n    <Nullable>enable</Nullable>\n{more}  </PropertyGroup>\n{group}</Project>\n'
        refers = '  <ItemGroup>\n    <ProjectReference Include="../Shop/Shop.csproj" />\n  </ItemGroup>\n'
        f = {"Shop.slnx": '<Solution>\n  <Project Path="App/App.csproj" />\n  <Project Path="Shop/Shop.csproj" />\n  <Project Path="Shop.Tests/Shop.Tests.csproj" />\n</Solution>\n', "Shop/Shop.csproj": project(), "App/App.csproj": project("    <OutputType>Exe</OutputType>\n", refers), "Shop.Tests/Shop.Tests.csproj": project("", refers),
             self.money: f"""namespace Shop.Core;

/// <summary>Amounts of money.</summary>
public static class Money
{{
    /// <summary>Adds the tax to a net amount.</summary>
    public static int {self.tax}(int net) => net + net / 5;

    /// <summary>Shows an amount to people.</summary>
    public static string {self.fmt}(int amount) => $"{{amount / 100}}.{{amount % 100:00}}";

    /// <summary>Nobody needs this.</summary>
    public static int {self.unused}(int value) => value * 3;
}}
""",
             self.cart_file: f"""using System.Collections.Generic;

namespace Shop.Core;

/// <summary>Things that somebody wants to buy.</summary>
public class {self.cart}
{{
    private readonly List<int> _items = [];

    public void Add(int item) => _items.Add(item);

    /// <summary>The sum with tax.</summary>
    public int {self.total}()
    {{
        var sum = 0;
        foreach (var item in _items) sum += Money.{self.tax}(item);
        return sum;
    }}
}}
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = "using System;\n" + "".join(f"using Shop.Features.F{d};\n" for d in range(self.n // 10)) + "\nvar sum = 0;\n" + "".join(f"sum += Feature{i:03d}.{self.run(i)}({i});\n" for i in last) + "Console.WriteLine(sum);\n"
        for i in range(self.n):
            if self.has_test(i): f[f"Shop.Tests/Feature{i:03d}Tests.cs"] = f"using Shop.Features.F{i // 10};\n\nnamespace Shop.Tests;\n\npublic static class Feature{i:03d}Tests\n{{\n    public static bool Runs() => Feature{i:03d}.{self.run(i)}(1) > 0;\n}}\n"
        return f
    def setup(self, root):
        import subprocess
        subprocess.run(["dotnet", "restore", "-v", "q"], cwd=root, check=True)
    def meta(self):
        f31 = self.feature_path(31)
        return dict(extensions=["cs"], sources=128, comment="//", new_tax="AddVat", tests=25, tests_of_36=["Shop.Tests/Feature036Tests.cs"], no_run="no test framework in the project",
                    wrong=(f"{self.tax}(amount + 35)", f'{self.tax}("x")', "cannot convert"), unknown=("Doubled(35)", "Missing(35)", "Missing"), syntax=("", "\npublic class Broken( {\n", "expected"),
                    signature=(f"{self.tax}(int net)", f"{self.tax}(int net, int rate)", "rate", 100), edit=("Doubled(34)", "Doubled(34) + 1"), wrong34=[f"{self.tax}(amount + 34)"],
                    warns_after_move=True, moved="Shop/Base/Money.cs", moved_feature="Shop/Extra/Feature033.cs", find="Cart.Total",
                    fix={"missing import": dict(file=f31, old="using Shop.Core;\n", new="", expect="using Shop.Core;"),
                         "unused import": dict(file=f31, old="using Shop.Core;\n", new="using Shop.Core;\nusing System.Text;\n", expect="System.Text", present=False)})
