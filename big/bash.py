from base import Project

class Bash(Project):
    name = "bash"
    tax, fmt, unused, cart, total = "add_tax", "format_price", "unused_helper", "cart_add", "cart_total"
    money, cart_file, main_file = "lib/core/money.sh", "lib/core/cart.sh", "main.sh"
    def run(self, i): return f"run_{i:03d}"
    def feature_path(self, i): return f"lib/features/f{i // 10}/feature_{i:03d}.sh"
    def feature(self, i):
        t = "#!/usr/bin/env bash\n"
        t += 'HERE="$(dirname "${BASH_SOURCE[0]}")"\n# shellcheck source=../../core/money.sh\nsource "$HERE/../../core/money.sh"\n'
        if self.has_cart(i): t += 'HERE="$(dirname "${BASH_SOURCE[0]}")"\n# shellcheck source=../../core/cart.sh\nsource "$HERE/../../core/cart.sh"\n'
        if self.has_previous(i): t += f'HERE="$(dirname "${{BASH_SOURCE[0]}}")"\n# shellcheck source=feature_{i-1:03d}.sh\nsource "$HERE/feature_{i-1:03d}.sh"\n'
        t += f'\n# Feature number {i}.\n{self.run(i)}() {{\n  local sum\n  sum="$({self.tax} $(($1 + {i})))"\n'
        if self.has_cart(i): t += f'  CART=()\n  {self.cart} "$sum"\n  sum="$({self.total})"\n'
        if self.has_previous(i): t += f'  sum=$((sum + $({self.run(i-1)} "$1")))\n'
        if i % 2 == 0: t += f'  [ -n "$({self.fmt} "$sum")" ] || return 1\n'
        return t + f'  echo $((sum + {i * 2}))\n}}\n'
    def files(self):
        f = {".shellcheckrc": "source-path=SCRIPTDIR\nexternal-sources=true\n", self.money: f"""#!/usr/bin/env bash
# Amounts of money.

# Adds the tax to a net amount.
{self.tax}() {{
  echo $(($1 + $1 / 5))
}}

# Shows an amount to people.
{self.fmt}() {{
  printf '%d.%02d\\n' $(($1 / 100)) $(($1 % 100))
}}

# Nobody needs this.
{self.unused}() {{
  echo $(($1 * 3))
}}
""",
             self.cart_file: f"""#!/usr/bin/env bash
# Things that somebody wants to buy.
HERE="$(dirname "${{BASH_SOURCE[0]}}")"
# shellcheck source=money.sh
source "$HERE/money.sh"

CART=()

{self.cart}() {{
  CART+=("$1")
}}

# The sum with tax.
{self.total}() {{
  local sum=0 item
  for item in "${{CART[@]}}"; do
    sum=$((sum + $({self.tax} "$item")))
  done
  echo "$sum"
}}
"""}
        for i in range(self.n): f[self.feature_path(i)] = self.feature(i)
        last = self.last_ones()
        f[self.main_file] = '#!/usr/bin/env bash\nset -euo pipefail\nROOT="$(dirname "${BASH_SOURCE[0]}")"\n' + "".join(f'# shellcheck source={self.feature_path(i)}\nsource "$ROOT/{self.feature_path(i)}"\n' for i in last) + "\nsum=0\n" + "".join(f'sum=$((sum + $({self.run(i)} {i})))\n' for i in last) + 'echo "$sum"\n'
        f["test/core/money_test.sh"] = f'#!/usr/bin/env bash\nHERE="$(dirname "${{BASH_SOURCE[0]}}")"\n# shellcheck source=../../lib/core/money.sh\nsource "$HERE/../../lib/core/money.sh"\n\n[ "$({self.tax} 100)" = 120 ] || exit 1\n[ "$({self.fmt} 1234)" = 12.34 ] || exit 1\n'
        for i in range(self.n):
            if self.has_test(i):
                f[f"test/features/feature_{i:03d}_test.sh"] = f'#!/usr/bin/env bash\nHERE="$(dirname "${{BASH_SOURCE[0]}}")"\n# shellcheck source=../../{self.feature_path(i)}\nsource "$HERE/../../{self.feature_path(i)}"\n\n[ "$({self.run(i)} 1)" -gt 0 ] || exit 1\n'
        return f
    def meta(self):
        return dict(no_hover=True, moved_feature="lib/extra/feature_033.sh", extensions=["sh"], sources=129, comment="#", tests=26, tests_of_36=["test/features/feature_036_test.sh"], can_run_tests=True, breaks_tests=("$1 / 5", "$1 / 4"),
                    unknown=("  echo $((sum + 70))\n", "  echo $((sum + 70)) \"$missing\"\n", "missing is referenced but not assigned"), syntax=("", "\nif true; then\n  echo 1\n", "xpected|ouldn't|parse"),
                    edit=("  echo $((sum + 68))\n", "  echo $((sum + 69))\n"), moved="lib/base/money.sh", new_tax="add_vat", find="cart_total", cart_extra=0)
