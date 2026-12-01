"""Regression-check behavior for inconclusive and passing baseline rows."""

import contextlib
import io
from pathlib import Path
import tempfile
import unittest

from regression_check import find_regressions, report_verdict


class RegressionCheckTests(unittest.TestCase):
    def test_inconclusive_baseline_detects_a_new_failure(self):
        baseline = {"Retrieval failures": ("0.000", "−49%", "INCONCLUSIVE")}
        for status, expected in (("FAIL", ["Retrieval failures"]),
                                 ("INCONCLUSIVE", []), ("PASS", [])):
            with self.subTest(status=status), contextlib.redirect_stdout(io.StringIO()):
                fresh = {"Retrieval failures": ("0.001", "−49%", status)}
                self.assertEqual(find_regressions(baseline, fresh), expected)

    def test_unavailable_fresh_baseline_fails_even_when_rates_are_zero(self):
        tracked = Path("eval/reports/2026-11-29-pilot/report.md")
        report = tracked.read_text()
        original = next(line for line in report.splitlines() if line.startswith("| Retrieval failures |"))
        with tempfile.TemporaryDirectory() as temp:
            baseline = Path(temp) / "baseline.md"
            fresh = Path(temp) / "fresh.md"
            baseline.write_text(report)
            for count, rate in ((0, "0.000"), (1, "0.021")):
                row = f"| Retrieval failures | {rate} ({count}/48) (baseline report unavailable) | −49% | 2 | INCONCLUSIVE |"
                fresh.write_text(report.replace(original, row))
                with self.subTest(count=count), contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                    self.assertEqual(report_verdict(baseline, fresh), 2)
            for measured in (
                "no denominator",
                "0.021 (1/48) fresh vs 0.100 baseline (delta −79.2%)",
            ):
                row = f"| Retrieval failures | {measured} | −49% | 2 | INCONCLUSIVE |"
                fresh.write_text(report.replace(original, row))
                with self.subTest(measured=measured), contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                    self.assertEqual(report_verdict(baseline, fresh), 2)
            fresh.write_text(report)
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(report_verdict(baseline, fresh), 0)

    def test_passing_baseline_detects_a_nonpassing_result(self):
        baseline = {"hit@5": ("1.000", "≥ 0.8", "PASS")}
        for status, expected in (("FAIL", ["hit@5"]),
                                 ("INCONCLUSIVE", ["hit@5"]), ("PASS", [])):
            with self.subTest(status=status), contextlib.redirect_stdout(io.StringIO()):
                fresh = {"hit@5": ("0.500", "≥ 0.8", status)}
                self.assertEqual(find_regressions(baseline, fresh), expected)


if __name__ == "__main__":
    unittest.main()
