from base import Project

class PowerShell(Project):
    name = "powershell"
    tax, fmt, unused, cart, total = "Add-Tax", "Format-Price", "Get-Unused", "New-Cart", "Get-CartTotal"
    money, cart_file, main_file = "src/Core/Money.ps1", "src/Core/Cart.ps1", "Main.ps1"
    def run(self, i): return f"Invoke-Run{i:03d}"
    def feature_path(self, i): return f"src/Features/F{i // 10}/Feature{i:03d}.ps1"
    def feature(self, i):
        t = '. "$PSScriptRoot/../../Core/Money.ps1"\n'
        if self.has_cart(i): t += '. "$PSScriptRoot/../../Core/Cart.ps1"\n'
        if self.has_previous(i): t += f'. "$PSScriptRoot/Feature{i-1:03d}.ps1"\n'
        t += f"\n<#\n.SYNOPSIS\n    Feature number {i}.\n#>\nfunction {self.run(i)} {{\n    param([int]$Amount)\n    $sum = {self.tax} -Net ($Amount + {i})\n"
        if self.has_cart(i): t += f"    $cart = {self.cart}\n    $cart.Add($sum)\n    $sum = {self.total} -Cart $cart\n"
        if self.has_previous(i): t += f"    $sum += {self.run(i-1)} -Amount $Amount\n"
        if i % 2 == 0: t += f"    if (-not ({self.fmt} -Amount $sum)) {{ throw 'empty' }}\n"
        return t + f"    return $sum + {i * 2}\n}}\n"
    def files(self):
        f = {self.money: f"""# Amounts of money.

<#
.SYNOPSIS
    Adds the tax to a net amount.
#>
function {self.tax} {{
    param([int]$Net)
    return $Net + [math]::Floor($Net / 5)
}}

# Shows an amount to people.
function {self.fmt} {{
    param([int]$Amount)
    return '{{0}}.{{1:d2}}' -f [int][math]::Floor($Amount / 100), ($Amount % 100)
}}

# Nobody needs this.
function {self.unused} {{
    param([int]$Value)
    return $Value * 3
}}
""",
             self.cart_file: f""". "$PSScriptRoot/Money.ps1"

# Things that somebody wants to buy.
function {self.cart} {{
    return , [System.Collections.Generic.List[int]]::new()
}}

# The sum with tax.
function {self.total} {{
    param([System.Collections.Generic.List[int]]$Cart)
    $sum = 0
    foreach ($item in $Cart) {{
        $sum += {self.tax} -Net $item
    }}
    return $sum
}}
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = "".join(f'. "$PSScriptRoot/{self.feature_path(i)}"\n' for i in last) + "\n$sum = 0\n" + "".join(f"$sum += {self.run(i)} -Amount {i}\n" for i in last) + "Write-Output $sum\n"
        f["tests/Core/Money.Tests.ps1"] = f"""Describe 'Money' {{
    It 'adds the tax' {{
        . "$PSScriptRoot/../../src/Core/Money.ps1"
        if (({self.tax} -Net 100) -ne 120) {{ throw 'wrong tax' }}
        if (({self.fmt} -Amount 1234) -ne '12.34') {{ throw 'wrong text' }}
    }}
}}
"""
        for i in range(self.n):
            if self.has_test(i):
                f[f"tests/Features/Feature{i:03d}.Tests.ps1"] = f"Describe 'Feature {i}' {{\n    It 'runs' {{\n        . \"$PSScriptRoot/../../{self.feature_path(i)}\"\n        if (({self.run(i)} -Amount 1) -le 0) {{ throw 'too small' }}\n    }}\n}}\n"
        return f
    def meta(self):
        return dict(moved_feature="src/Extra/Feature033.ps1", extensions=["ps1"], sources=129, comment="#", tests=26, tests_of_36=["tests/Features/Feature036.Tests.ps1"], can_run_tests=True, breaks_tests=("$Net / 5", "$Net / 4"),
                    syntax=("", "\nfunction Broken {\n", "issing"), cases={"style": ("    return $sum + 70\n", "    $unneeded = 1\n    return $sum + 70\n", "assigned but never used")},
                    edit=("    return $sum + 68\n", "    return $sum + 69\n"), moved="src/Base/Money.ps1", new_tax="Add-Vat", find="Get-CartTotal", expect={"rename": "rename"})
