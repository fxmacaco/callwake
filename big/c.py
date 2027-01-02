import cpp

class C(cpp.Cpp):
    name, end, head, compiler = "c", "c", "h", "-std=c17"
    extensions = ["c", "h"]
    def use_cart(self): return f"    struct {self.cart} cart = {{{{0}}, 0}};\n    cart_add(&cart, sum);\n    sum = {self.total}(&cart);\n"
    def use_fmt(self): return f"    char text[32];\n    if ({self.fmt}(text, sizeof text, sum) == 0) return 0;\n"
    def core(self):
        return {self.money: f"""#pragma once

#include <stddef.h>

/// Adds the tax to a net amount.
int {self.tax}(int net);

/// Shows an amount to people.
int {self.fmt}(char *text, size_t size, int amount);

/// Nobody needs this.
int {self.unused}(int value);
""", "src/core/money.c": f"""#include "money.h"

#include <stdio.h>

int {self.tax}(int net) {{ return net + net / 5; }}

int {self.fmt}(char *text, size_t size, int amount) {{ return snprintf(text, size, "%d.%02d", amount / 100, amount % 100); }}

int {self.unused}(int value) {{ return value * 3; }}
""", self.cart_file: f"""#pragma once

/// Things that somebody wants to buy.
struct {self.cart} {{
    int items[8];
    int count;
}};

void cart_add(struct {self.cart} *cart, int item);

/// The sum with tax.
int {self.total}(const struct {self.cart} *cart);
""", "src/core/cart.c": f"""#include "cart.h"

#include "money.h"

void cart_add(struct {self.cart} *cart, int item) {{ cart->items[cart->count++] = item; }}

int {self.total}(const struct {self.cart} *cart) {{
    int sum = 0;
    for (int i = 0; i < cart->count; i++) sum += {self.tax}(cart->items[i]);
    return sum;
}}
"""}
    def main(self, last): return super().main(last).replace("#include <iostream>", "#include <stdio.h>").replace("std::cout << sum", 'printf("%d\\n", sum)')
    sources = 231
    def meta(self): return super().meta() | dict(find="Cart", wrong=(f"{self.tax}(amount + 35)", f'{self.tax}(missing_type)', "missing_type"))
