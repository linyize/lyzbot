# Instructions

`/app/calc.py` is currently broken (it does not even import). Fix it:

1. Fix the syntax error so the module imports cleanly.
2. `safe_div(a, b)` currently raises `ZeroDivisionError` when `b == 0`; make it return `None` in that case and `a / b` otherwise.
3. Keep the existing function names and signatures (`square`, `cube`, `safe_div`) unchanged, and make sure `square` and `cube` behave correctly.
