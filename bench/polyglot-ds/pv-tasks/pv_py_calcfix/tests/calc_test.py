import unittest

from calc import square, cube, safe_div


class CalcTest(unittest.TestCase):
    def test_square(self):
        self.assertEqual(square(3), 9)

    def test_cube(self):
        self.assertEqual(cube(2), 8)

    def test_safe_div(self):
        self.assertEqual(safe_div(6, 3), 2)

    def test_safe_div_zero(self):
        self.assertIsNone(safe_div(1, 0))


if __name__ == "__main__":
    unittest.main()
