"""Regression-check behavior for inconclusive and passing baseline rows."""

import contextlib
import io
import unittest

from regression_check import find_regressions


class RegressionCheckTests(unittest.TestCase):
    def test_inconclusive_baseline_detects_a_new_failure(self):
        baseline = {"Retrieval failures": ("0.000", "−49%", "INCONCLUSIVE")}
        for status, expected in (("FAIL", ["Retrieval failures"]),
                                 ("INCONCLUSIVE", []), ("PASS", [])):
            with self.subTest(status=status), contextlib.redirect_stdout(io.StringIO()):
                fresh = {"Retrieval failures": ("0.001", "−49%", status)}
                self.assertEqual(find_regressions(baseline, fresh), expected)

    def test_passing_baseline_detects_a_nonpassing_result(self):
        baseline = {"hit@5": ("1.000", "≥ 0.8", "PASS")}
        for status, expected in (("FAIL", ["hit@5"]),
                                 ("INCONCLUSIVE", ["hit@5"]), ("PASS", [])):
            with self.subTest(status=status), contextlib.redirect_stdout(io.StringIO()):
                fresh = {"hit@5": ("0.500", "≥ 0.8", status)}
                self.assertEqual(find_regressions(baseline, fresh), expected)


if __name__ == "__main__":
    unittest.main()
