//! The gate table (docs/implementation/14 §Gate table).
//!
//! A FAIL blocks the phase transition; an INCONCLUSIVE (no denominator, no
//! baseline) is also a block. The protocol forbids widening the margin to
//! fit the data.

use serde::Serialize;

use crate::baseline::BaselineFailureRate;
use crate::metrics::{Fraction, SuiteMetrics};

/// The status of one gate (docs/implementation/14 §Gate table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum GateStatus {
    /// Measured and inside the threshold.
    Pass,
    /// Measured and outside the threshold; blocks the phase transition.
    Fail,
    /// Not measurable in this run; also a block.
    Inconclusive,
}

impl GateStatus {
    /// The table spelling, identical to the `--json` spelling.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Inconclusive => "INCONCLUSIVE",
        }
    }
}

/// One row of the gate table.
#[derive(Debug, Clone, Serialize)]
pub struct Gate {
    /// The gate name, as docs/implementation/14 prints it.
    pub gate: &'static str,
    /// The measured value, formatted for the table.
    pub measured: String,
    /// The threshold, as docs/implementation/14 states it.
    pub threshold: &'static str,
    /// The phase whose transition the gate blocks.
    pub phase: u8,
    /// The status.
    pub status: GateStatus,
}

/// Evaluates the six gates of docs/implementation/14 §Gate table against
/// the suite metrics, the subprocess p95, and the failure-rate baseline
/// the tracked gate report records (`None`: no usable baseline report).
#[must_use]
pub fn evaluate(
    metrics: &SuiteMetrics,
    p95_ms: Option<f64>,
    failure_baseline: Option<&BaselineFailureRate>,
) -> Vec<Gate> {
    vec![
        fraction_gate("Symbol recall", metrics.symbol_recall, 0.95, "≥ 0.95", 1),
        fraction_gate("hit@5", metrics.hit_at_5, 0.8, "≥ 0.8", 1),
        p95_gate(p95_ms),
        Gate {
            gate: "Cost per 1,000 queries",
            measured: "$0.00".to_owned(),
            threshold: "≤ $0.20 frontier-class",
            phase: 3,
            status: GateStatus::Pass,
        },
        failure_gate(metrics.failure_rate, failure_baseline),
        fraction_gate(
            "Version correctness",
            metrics.version_correctness,
            0.99,
            "≥ 0.99",
            1,
        ),
    ]
}

/// Whether every gate passes; any other status blocks the transition
/// (docs/implementation/14 §Gate table).
#[must_use]
pub fn all_pass(gates: &[Gate]) -> bool {
    gates.iter().all(|g| g.status == GateStatus::Pass)
}

/// Builds one fraction-threshold gate row; an empty denominator is
/// INCONCLUSIVE, also a block.
fn fraction_gate(
    gate: &'static str,
    fraction: Fraction,
    threshold: f64,
    label: &'static str,
    phase: u8,
) -> Gate {
    let status = if fraction.total == 0 {
        GateStatus::Inconclusive
    } else if fraction.value() >= threshold {
        GateStatus::Pass
    } else {
        GateStatus::Fail
    };
    Gate {
        gate,
        measured: if fraction.total == 0 {
            "no denominator".to_owned()
        } else {
            fraction.display()
        },
        threshold: label,
        phase,
        status,
    }
}

/// The −49% failure-rate delta the protocol fixes; never widened
/// (docs/implementation/14 §Gate table, docs/implementation/14 §Regression
/// gate).
const FAILURE_REMAINDER_PERCENT: u128 = 51;
const PERCENT_SCALE: u128 = 100;

/// Compares exact fractions without rounding the threshold boundary.
fn exact_failure_pass(fresh: Fraction, baseline: (u128, u128)) -> Option<bool> {
    if baseline.1 == 0 || baseline.0 > baseline.1 || fresh.hits > fresh.total {
        return None;
    }
    let fresh_hits = u128::try_from(fresh.hits).ok()?;
    let fresh_total = u128::try_from(fresh.total).ok()?;
    let left = fresh_hits
        .checked_mul(baseline.1)?
        .checked_mul(PERCENT_SCALE)?;
    let right = fresh_total
        .checked_mul(baseline.0)?
        .checked_mul(FAILURE_REMAINDER_PERCENT)?;
    Some(left <= right)
}

/// Builds the Retrieval-failures gate row (docs/implementation/14 §Gate
/// table). The baseline is the rate a tracked gate report records:
///
/// - baseline > 0: PASS iff the relative delta `(fresh − baseline) /
///   baseline` is at most −49%; the measured cell shows the fresh rate,
///   the baseline, and the delta percentage.
/// - baseline 0.000: INCONCLUSIVE when the fresh rate is also 0.000,
///   because the relative delta is undefined; any fresh failure FAILs.
/// - no usable baseline report: INCONCLUSIVE, also a block.
///
/// An empty fresh denominator is INCONCLUSIVE under every branch: the
/// suite measured nothing.
fn failure_gate(fresh: Fraction, baseline: Option<&BaselineFailureRate>) -> Gate {
    let gate = "Retrieval failures";
    let Some(baseline) = baseline else {
        return Gate {
            gate,
            measured: format!("{} (baseline report unavailable)", fresh.display()),
            threshold: "−49% vs the Phase 1 gate baseline",
            phase: 2,
            status: GateStatus::Inconclusive,
        };
    };
    let threshold = failure_threshold(baseline.rate);
    let (measured, status) = if fresh.total == 0 {
        ("no denominator".to_owned(), GateStatus::Inconclusive)
    } else if baseline.rate == 0.0 {
        (
            format!(
                "{} fresh vs 0.000 baseline (delta undefined)",
                fresh.display()
            ),
            if fresh.hits == 0 {
                GateStatus::Inconclusive
            } else {
                GateStatus::Fail
            },
        )
    } else {
        let delta = (fresh.value() - baseline.rate) / baseline.rate;
        // The delta prints the Unicode minus — the glyph every threshold
        // cell uses — so the sign formats by hand (`{:+.1}` would print
        // the ASCII one).
        (
            format!(
                "{} fresh vs {:.3} baseline (delta {}{:.1}%)",
                fresh.display(),
                baseline.rate,
                if delta < 0.0 { "\u{2212}" } else { "+" },
                (delta * 100.0).abs(),
            ),
            match baseline
                .ratio
                .and_then(|ratio| exact_failure_pass(fresh, ratio))
            {
                Some(true) => GateStatus::Pass,
                Some(false) => GateStatus::Fail,
                None => GateStatus::Inconclusive,
            },
        )
    };
    Gate {
        gate,
        measured,
        threshold,
        phase: 2,
        status,
    }
}

/// The Retrieval-failures threshold label identifies an undefined delta.
fn failure_threshold(baseline: f64) -> &'static str {
    if baseline == 0.0 {
        "−49% vs the Phase 1 gate baseline (delta undefined when baseline is 0.000)"
    } else {
        "−49% vs the Phase 1 gate baseline"
    }
}

/// Builds the p95 gate row.
fn p95_gate(p95_ms: Option<f64>) -> Gate {
    let status = match p95_ms {
        None => GateStatus::Inconclusive,
        Some(ms) if ms < 400.0 => GateStatus::Pass,
        Some(_) => GateStatus::Fail,
    };
    Gate {
        gate: "p95 latency",
        measured: p95_ms.map_or_else(
            || "not measured".to_owned(),
            |ms| format!("{ms:.1} ms (subprocess `devdocs search`, after one warmup)"),
        ),
        threshold: "< 400 ms",
        phase: 1,
        status,
    }
}

#[cfg(test)]
mod tests {
    // Tests use unwrap/expect for setup and asserts; a panic fails the test (tracked in #87).
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{FAILURE_REMAINDER_PERCENT, GateStatus, all_pass, evaluate};
    use crate::baseline::BaselineFailureRate;
    use crate::metrics::SuiteMetrics;

    fn metrics(
        hit: (usize, usize),
        recall: (usize, usize),
        failures: (usize, usize),
        version: (usize, usize),
    ) -> SuiteMetrics {
        let frac = |(hits, total): (usize, usize)| crate::metrics::Fraction { hits, total };
        SuiteMetrics {
            hit_at_5: frac(hit),
            symbol_recall: frac(recall),
            failure_rate: frac(failures),
            version_correctness: frac(version),
        }
    }

    #[test]
    fn measurable_gates_pass_and_the_missing_baseline_blocks() {
        let m = metrics((1, 1), (1, 1), (0, 1), (1, 1));
        let gates = evaluate(&m, Some(50.0), None);
        for gate in &gates {
            let expected = if gate.gate == "Retrieval failures" {
                // No baseline report exists, so the gate cannot be judged.
                GateStatus::Inconclusive
            } else {
                GateStatus::Pass
            };
            assert_eq!(gate.status, expected, "{gate:?}");
        }
        // An INCONCLUSIVE gate is also a block (docs/implementation/14).
        assert!(!all_pass(&gates));
    }

    #[test]
    fn failing_fractions_fail_and_empty_denominators_block() {
        let m = metrics((0, 1), (0, 0), (0, 1), (1, 1));
        let gates = evaluate(&m, Some(50.0), None);
        let hit = gates.iter().find(|g| g.gate == "hit@5").unwrap();
        assert_eq!(hit.status, GateStatus::Fail);
        let recall = gates.iter().find(|g| g.gate == "Symbol recall").unwrap();
        assert_eq!(recall.status, GateStatus::Inconclusive);
        assert_eq!(recall.measured, "no denominator");
        assert!(!all_pass(&gates));
    }

    /// An all-unanswerable suite serves nothing, so version correctness has
    /// no denominator: the gate is INCONCLUSIVE, also a block.
    #[test]
    fn an_empty_version_correctness_denominator_is_inconclusive() {
        let m = metrics((1, 1), (1, 1), (0, 1), (0, 0));
        let gates = evaluate(&m, Some(50.0), None);
        let version = gates
            .iter()
            .find(|g| g.gate == "Version correctness")
            .unwrap();
        assert_eq!(version.status, GateStatus::Inconclusive);
        assert_eq!(version.measured, "no denominator");
        assert!(!all_pass(&gates));
    }

    #[test]
    fn p95_judges_the_400ms_threshold() {
        let m = metrics((1, 1), (1, 1), (0, 1), (1, 1));
        let over = evaluate(&m, Some(400.5), None);
        assert_eq!(
            over.iter()
                .find(|g| g.gate == "p95 latency")
                .unwrap()
                .status,
            GateStatus::Fail
        );
        let under = evaluate(&m, Some(399.9), None);
        assert_eq!(
            under
                .iter()
                .find(|g| g.gate == "p95 latency")
                .unwrap()
                .status,
            GateStatus::Pass
        );
        let none = evaluate(&m, None, None);
        assert_eq!(
            none.iter()
                .find(|g| g.gate == "p95 latency")
                .unwrap()
                .status,
            GateStatus::Inconclusive
        );
    }

    /// The Retrieval-failures row keeps its name and position in the table
    /// (`eval/regression_check.py` compares rows by name).
    #[test]
    fn the_failure_row_keeps_its_name_and_position() {
        let m = metrics((1, 1), (1, 1), (0, 1), (1, 1));
        let gates = evaluate(&m, Some(50.0), None);
        let position = gates
            .iter()
            .position(|g| g.gate == "Retrieval failures")
            .unwrap();
        assert_eq!(position, 4, "{gates:?}");
    }

    /// A zero baseline cannot establish a relative improvement.
    #[test]
    fn a_zero_baseline_leaves_a_clean_fresh_run_inconclusive() {
        let m = metrics((1, 1), (1, 1), (0, 48), (1, 1));
        let baseline = BaselineFailureRate {
            rate: 0.0,
            ratio: Some((0, 1)),
        };
        let gate = gate(&m, baseline);
        assert_eq!(gate.status, GateStatus::Inconclusive);
        assert_eq!(
            gate.measured,
            "0.000 (0/48) fresh vs 0.000 baseline (delta undefined)"
        );
        assert_eq!(
            gate.threshold,
            "−49% vs the Phase 1 gate baseline (delta undefined when baseline is 0.000)"
        );
        assert!(!all_pass(&evaluate(&m, Some(50.0), Some(&baseline))));
    }

    /// Baseline 0.000 and any fresh failure: FAIL. The protocol forbids
    /// widening the margin, so a regression cannot hide behind the
    /// degenerate baseline.
    #[test]
    fn a_zero_baseline_fails_any_fresh_failure() {
        let m = metrics((1, 1), (1, 1), (1, 48), (1, 1));
        let baseline = BaselineFailureRate {
            rate: 0.0,
            ratio: Some((0, 1)),
        };
        let gate = gate(&m, baseline);
        assert_eq!(gate.status, GateStatus::Fail);
    }

    /// Baseline > 0: the relative-delta branch. Half the baseline delta
    /// (−50%) passes; a −40% delta fails.
    #[test]
    fn a_positive_baseline_judges_the_relative_delta() {
        let baseline = BaselineFailureRate {
            rate: 0.100,
            ratio: Some((1, 10)),
        };
        let better = metrics((1, 1), (1, 1), (5, 100), (1, 1)); // 0.050 fresh
        assert_eq!(gate(&better, baseline).status, GateStatus::Pass);
        let worse = metrics((1, 1), (1, 1), (6, 100), (1, 1)); // 0.060 fresh
        assert_eq!(gate(&worse, baseline).status, GateStatus::Fail);
    }

    #[test]
    fn the_exact_minus_49_percent_boundary_passes_without_float_rounding() {
        let baseline = BaselineFailureRate {
            rate: 1.0 / 3.0,
            ratio: Some((1, 3)),
        };
        let boundary = metrics((1, 1), (1, 1), (17, 100), (1, 1));
        let above = metrics((1, 1), (1, 1), (18, 100), (1, 1));
        assert_eq!(gate(&boundary, baseline).status, GateStatus::Pass);
        assert_eq!(gate(&above, baseline).status, GateStatus::Fail);
    }

    #[test]
    fn a_historical_decimal_baseline_passes_at_the_exact_boundary() {
        let baseline = crate::baseline::parse_failure_rate(
            "| Retrieval failures | 0.100 (historical note) | threshold |",
        )
        .unwrap();
        let boundary = metrics((1, 1), (1, 1), (51, 1000), (1, 1));
        assert_eq!(gate(&boundary, baseline).status, GateStatus::Pass);
    }

    /// The measured cell of the relative-delta branch names the fresh
    /// rate, the baseline, and the delta percentage.
    #[test]
    fn the_relative_delta_measured_cell_shows_all_three_values() {
        let baseline = BaselineFailureRate {
            rate: 0.100,
            ratio: Some((1, 10)),
        };
        let m = metrics((1, 1), (1, 1), (5, 100), (1, 1));
        let gate = gate(&m, baseline);
        assert_eq!(
            gate.measured, "0.050 (5/100) fresh vs 0.100 baseline (delta −50.0%)",
            "{gate:?}"
        );
    }

    /// No usable baseline report: INCONCLUSIVE, still a block — the gate
    /// protocol keeps its honest state when the baseline cannot load.
    #[test]
    fn a_missing_or_malformed_baseline_is_inconclusive() {
        let m = metrics((1, 1), (1, 1), (0, 1), (1, 1));
        let gates = evaluate(&m, Some(50.0), None);
        let gate = gates
            .iter()
            .find(|g| g.gate == "Retrieval failures")
            .unwrap();
        assert_eq!(gate.status, GateStatus::Inconclusive);
        assert_eq!(gate.threshold, "−49% vs the Phase 1 gate baseline");
        assert!(!all_pass(&gates));
    }

    /// An empty fresh denominator is INCONCLUSIVE under every branch.
    #[test]
    fn an_empty_fresh_denominator_is_inconclusive() {
        let m = metrics((1, 1), (1, 1), (0, 0), (1, 1));
        let baseline = BaselineFailureRate {
            rate: 0.5,
            ratio: Some((1, 2)),
        };
        assert_eq!(gate(&m, baseline).measured, "no denominator");
        assert_eq!(gate(&m, baseline).status, GateStatus::Inconclusive);
    }

    /// The threshold constant is the protocol's −49% and never widens.
    #[test]
    fn the_delta_threshold_stays_at_minus_49_percent() {
        assert_eq!(FAILURE_REMAINDER_PERCENT, 51);
    }

    /// One Retrieval-failures row for a suite and baseline.
    fn gate(m: &SuiteMetrics, baseline: BaselineFailureRate) -> super::Gate {
        evaluate(m, Some(50.0), Some(&baseline))
            .into_iter()
            .find(|g| g.gate == "Retrieval failures")
            .unwrap()
    }
}
