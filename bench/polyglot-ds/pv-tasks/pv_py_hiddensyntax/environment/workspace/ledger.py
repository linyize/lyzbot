"""In-memory ledger helpers used by the reporting scripts."""


class Ledger:
    """Collects rows of (category, amount, note) and aggregates them."""

    def __init__(self):
        self.rows = []

    def add(self, category, amount, note=""):
        self.rows.append({"category": category, "amount": amount, "note": note})
        return self

    def total(self):
        return sum(row["amount"] for row in self.rows)

    def by_category(self):
        totals = {}
        for row in self.rows:
            key = row["category"]
            if key in totals:
                totals[key] += row["amount"]
            else
                totals[key] = row["amount"]
        return totals

    def categories(self):
        seen = []
        for row in self.rows:
            if row["category"] not in seen:
                seen.append(row["category"])
        return seen


def merge_ledgers(parts):
    """Combine several Ledger objects into a new Ledger (input untouched)."""
    merged = Ledger()
    for part in parts:
        for row in part.rows:
            merged.add(row["category"], row["amount"], row["note"])
    return merged


def summarize(rows):
    """Return {category: sum_of_amounts} for a list of row dicts."""
    totals = {}
    for row in rows:
        key = row["category"]
        if key in totals:
            totals[key] += row["amount"]
        else:
            totals[key] = row["amount"]
    return totals
