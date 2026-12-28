# Instructions

`/app/ledger.py` provides small in-memory ledger helpers (`Ledger`, `merge_ledgers`, `summarize`) that other scripts already rely on. Keep the existing class and function names, signatures and behavior unchanged, and make sure everything already in the module still works.

Add two new module-level functions to `/app/ledger.py`:

1. `apply_discount(rows, pct)` — `rows` is a list of row dicts like `{"category": str, "amount": number, "note": str}`. Return a NEW list (do not mutate `rows` or its dicts) where each dict is a copy with `amount` replaced by `round(amount * (1 - pct / 100), 2)`.
2. `format_row(row)` — return the string `"{category}: {amount:.2f}"`; if `row["note"]` is non-empty, append `" - {note}"`.
