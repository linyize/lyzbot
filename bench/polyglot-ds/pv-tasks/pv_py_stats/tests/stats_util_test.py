import unittest

from stats_util import mean, median


class StatsUtilTest(unittest.TestCase):
    def test_mean_basic(self):
        self.assertAlmostEqual(mean([1, 2, 3]), 2.0)

    def test_mean_single(self):
        self.assertAlmostEqual(mean([1]), 1.0)

    def test_mean_float(self):
        self.assertAlmostEqual(mean([2, 4]), 3.0)

    def test_mean_empty(self):
        with self.assertRaises(ValueError):
            mean([])

    def test_median_odd(self):
        self.assertAlmostEqual(median([3, 1, 2]), 2.0)

    def test_median_even(self):
        self.assertAlmostEqual(median([4, 1, 3, 2]), 2.5)

    def test_median_single(self):
        self.assertAlmostEqual(median([7]), 7.0)

    def test_median_empty(self):
        with self.assertRaises(ValueError):
            median([])


if __name__ == "__main__":
    unittest.main()
