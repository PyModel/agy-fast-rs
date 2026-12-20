"""Unit tests for scripts/generate_benchmark_charts.py."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPTS_DIR.parent
sys.path.insert(0, str(SCRIPTS_DIR))

import generate_benchmark_charts as charts


class GenerateBenchmarkChartsTests(unittest.TestCase):
    def test_generates_valid_svgs_matching_measured_benchmarks_json(self) -> None:
        bench_path = REPO_ROOT / "site/data/benchmarks.json"
        data = json.loads(bench_path.read_text(encoding="utf-8"))
        self.assertIn("vsTypescript", data)

        with tempfile.TemporaryDirectory(prefix="agy-fast-charts-test-") as tmp:
            written = charts.generate_all(data, Path(tmp))
            self.assertEqual(len(written), 4)
            names = {p.name for p in written}
            self.assertEqual(
                names,
                {
                    "bench-speed-vs-ts-dark.svg",
                    "bench-speed-vs-ts-light.svg",
                    "bench-tokens-vs-ts-dark.svg",
                    "bench-tokens-vs-ts-light.svg",
                },
            )
            for path in written:
                raw = path.read_text(encoding="utf-8")
                root = ET.fromstring(raw)
                self.assertTrue(root.tag.endswith("svg"))
                self.assertIn(data["project"]["gitSha"], raw)
                self.assertIn(data["vsTypescript"]["reference"]["gitSha"], raw)

            speed_dark = (Path(tmp) / "bench-speed-vs-ts-dark.svg").read_text(encoding="utf-8")
            search4_spd = f'{data["vsTypescript"]["latency"]["polyglot"]["search4"]["p50Speedup"]["ink"]:.1f}x faster'
            self.assertIn(search4_spd, speed_dark)
            self.assertIn(f'{data["vsTypescript"]["memoryRssMb"]["rust"]:.2f} MB', speed_dark)

            tokens_light = (Path(tmp) / "bench-tokens-vs-ts-light.svg").read_text(encoding="utf-8")
            q6_ratio = f'{data["contextCompression"]["quickOutline6RustFiles"]["reductionRatio"]:.1f}x fewer'
            self.assertIn(q6_ratio, tokens_light)
            self.assertIn(f'{data["vsTypescript"]["promptOverheadPerTurn"]["combined"]["tsDefault"]["estTokens"]:,} tok', tokens_light)

    def test_committed_assets_match_benchmarks_json(self) -> None:
        bench_path = REPO_ROOT / "site/data/benchmarks.json"
        data = json.loads(bench_path.read_text(encoding="utf-8"))
        for theme in ("dark", "light"):
            expected_speed = charts.render_speed_chart(data, theme)
            actual_speed = (REPO_ROOT / "assets" / f"bench-speed-vs-ts-{theme}.svg").read_text(encoding="utf-8")
            self.assertEqual(actual_speed, expected_speed, f"assets/bench-speed-vs-ts-{theme}.svg is stale; rerun scripts/generate_benchmark_charts.py")

            expected_tokens = charts.render_tokens_chart(data, theme)
            actual_tokens = (REPO_ROOT / "assets" / f"bench-tokens-vs-ts-{theme}.svg").read_text(encoding="utf-8")
            self.assertEqual(actual_tokens, expected_tokens, f"assets/bench-tokens-vs-ts-{theme}.svg is stale; rerun scripts/generate_benchmark_charts.py")


if __name__ == "__main__":
    unittest.main()
