import unittest

from bench_mcp import validate
from bench_polyglot import summarize_ms


class ComparisonTests(unittest.TestCase):
    def test_timing_noise_and_revisions_do_not_hide_different_output(self):
        self.assertEqual(validate("checks", "(23ms)\nalpha", ["alpha"], "(TIME)\nalpha"), "(TIME)\nalpha")
        self.assertEqual(validate("slice", "a [rev:123abc]\nx", ["x"], "a\nx"), "a\nx")
        with self.assertRaises(ValueError):
            validate("slice", "a [rev:123abc]\nx extra", ["x"], "a\nx")
        with self.assertRaises(ValueError):
            validate("search4", "a.ts", ["a.ts", "b.rs"], None)

    def test_even_sample_median_and_nearest_rank_tail(self):
        stats = summarize_ms(list(range(20, 0, -1)))
        self.assertEqual(stats["p50Ms"], 10.5)
        self.assertEqual(stats["p95Ms"], 19)
