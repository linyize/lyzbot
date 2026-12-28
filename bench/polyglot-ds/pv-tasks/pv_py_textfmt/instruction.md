# Instructions

`/app/textfmt.py` already contains working `slugify` and `title_case` helpers that other code depends on — keep their names, signatures and behavior exactly as they are.

Implement the missing `truncate(text, width)`:

- if `len(text) <= width`, return `text` unchanged;
- otherwise return the first `width - 1` characters followed by `…` (U+2026), so the result is exactly `width` characters long;
- `width` is always >= 1.
