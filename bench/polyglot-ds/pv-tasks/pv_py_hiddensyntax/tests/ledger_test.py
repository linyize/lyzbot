import unittest

from ledger import Ledger, merge_ledgers, summarize, apply_discount, format_row


class LedgerTest(unittest.TestCase):
    def test_add_total_categories(self):
        led = Ledger().add("food", 10).add("rent", 700, "jan").add("food", 2.5)
        self.assertEqual(led.total(), 712.5)
        self.assertEqual(led.categories(), ["food", "rent"])

    def test_by_category(self):
        led = Ledger().add("food", 10).add("rent", 700, "jan").add("food", 2.5)
        self.assertEqual(led.by_category(), {"food": 12.5, "rent": 700})

    def test_merge_and_summarize(self):
        a = Ledger().add("food", 10)
        b = Ledger().add("food", 5).add("rent", 100)
        m = merge_ledgers([a, b])
        self.assertEqual(len(a.rows), 1)
        self.assertEqual(m.total(), 115)
        self.assertEqual(summarize(m.rows), {"food": 15, "rent": 100})

    def test_apply_discount(self):
        rows = [{"category": "food", "amount": 10.0, "note": ""},
                {"category": "rent", "amount": 33.33, "note": "jan"}]
        out = apply_discount(rows, 15)
        self.assertEqual(out[0]["amount"], 8.5)
        self.assertEqual(out[1]["amount"], 28.33)
        self.assertEqual(rows[0]["amount"], 10.0)   # input not mutated
        self.assertIsNot(out[0], rows[0])

    def test_format_row(self):
        self.assertEqual(format_row({"category": "food", "amount": 10, "note": ""}), "food: 10.00")
        self.assertEqual(format_row({"category": "rent", "amount": 33.333, "note": "jan"}),
                         "rent: 33.33 - jan")


if __name__ == "__main__":
    unittest.main()
