import unittest

from textfmt import slugify, title_case, truncate


class TextFmtTest(unittest.TestCase):
    def test_slugify_unchanged(self):
        self.assertEqual(slugify("Hello World"), "hello-world")

    def test_title_case_unchanged(self):
        self.assertEqual(title_case("hello world"), "Hello World")

    def test_truncate_noop(self):
        self.assertEqual(truncate("abc", 5), "abc")
        self.assertEqual(truncate("hello", 5), "hello")

    def test_truncate_shortens(self):
        self.assertEqual(truncate("abcdef", 4), "abc\u2026")

    def test_truncate_exact_len(self):
        self.assertEqual(len(truncate("abcdefgh", 3)), 3)


if __name__ == "__main__":
    unittest.main()
