//! The failure-rate baseline the Retrieval-failures gate compares against
//! (docs/implementation/14 §Gate table): the rate a tracked gate report
//! records. The baseline report is the tracked `report.md` copy, never the
//! gitignored run scratch.

use std::path::Path;

use crate::error::EvalError;

/// The failure rate a tracked gate report records.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BaselineFailureRate {
    /// The recorded failure rate.
    pub rate: f64,
    /// Exact fraction from counts or the historical decimal rate.
    pub ratio: Option<(u128, u128)>,
}

/// Reads the recorded failure rate out of a rendered gate report.
///
/// Two lines carry the rate: the gate-table row whose first cell names the
/// gate (`Retrieval failures`) and the metrics row whose first cell is
/// `failure rate`. Both print the value as a leading three-decimal number,
/// optionally followed by a parenthetical — the raw counts on a generated
/// report, a free-text note on the Phase 1 report. Counts take precedence
/// over the rounded rate. The gate-table row wins
/// when both appear; a report with neither line, or with a value cell that
/// does not start with a parseable number, yields `None`.
#[must_use]
pub fn parse_failure_rate(report: &str) -> Option<BaselineFailureRate> {
    let mut metrics_line: Option<&str> = None;
    for line in report.lines() {
        let Some((first, second)) = row_cells(line) else {
            continue;
        };
        if first == "Retrieval failures" {
            return parse_value(second);
        }
        if first == "failure rate" && metrics_line.is_none() {
            metrics_line = Some(second);
        }
    }
    metrics_line.and_then(parse_value)
}

/// Splits a Markdown table row into its first two trimmed cells; `None`
/// for any other line.
fn row_cells(line: &str) -> Option<(&str, &str)> {
    let mut cells = line.split('|');
    // The leading split before the first `|` is empty on a table row.
    if !cells.next()?.trim().is_empty() {
        return None;
    }
    let first = cells.next()?.trim();
    let second = cells.next()?.trim();
    (!first.is_empty() && !second.is_empty()).then_some((first, second))
}

/// Counts in generated reports retain the precision lost in display.
fn parse_value(cell: &str) -> Option<BaselineFailureRate> {
    let displayed = parse_leading_number(cell)?;
    if !(0.0..=1.0).contains(&displayed) {
        return None;
    }
    let Some(parenthetical) = cell.split_once('(').map(|(_, tail)| tail) else {
        return Some(BaselineFailureRate {
            rate: displayed,
            ratio: Some(decimal_ratio(cell)?),
        });
    };
    let counts = parenthetical.split(')').next()?;
    if !counts.contains('/') {
        return Some(BaselineFailureRate {
            rate: displayed,
            ratio: Some(decimal_ratio(cell)?),
        });
    }
    if !parenthetical.contains(')') {
        return None;
    }
    let (hits, total) = counts.split_once('/')?;
    let hits: u32 = hits.trim().parse().ok()?;
    let total: u32 = total.trim().parse().ok()?;
    if total == 0 || hits > total {
        return None;
    }
    Some(BaselineFailureRate {
        rate: f64::from(hits) / f64::from(total),
        ratio: Some((u128::from(hits), u128::from(total))),
    })
}

/// Converts the displayed decimal to an exact fraction when representable.
fn decimal_ratio(cell: &str) -> Option<(u128, u128)> {
    let number: String = cell
        .trim_start()
        .trim_start_matches('+')
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let (whole, fractional) = number.split_once('.').unwrap_or((&number, ""));
    let denominator = 10_u128.checked_pow(u32::try_from(fractional.len()).ok()?)?;
    let numerator = whole
        .parse::<u128>()
        .ok()?
        .checked_mul(denominator)?
        .checked_add(if fractional.is_empty() {
            0
        } else {
            fractional.parse().ok()?
        })?;
    Some((numerator, denominator))
}

/// The decimal number the cell text starts with; `None` when the text
/// starts with anything else or the number is malformed (`parse` rejects
/// empty strings and stray dots).
fn parse_leading_number(cell: &str) -> Option<f64> {
    let mut number = String::new();
    let mut chars = cell.trim_start().chars().peekable();
    if matches!(chars.peek(), Some('-' | '+')) {
        number.push(chars.next()?);
    }
    for c in chars {
        if c.is_ascii_digit() || c == '.' {
            number.push(c);
        } else {
            break;
        }
    }
    number.parse::<f64>().ok()
}

/// Loads the failure rate the tracked report at `path` records.
///
/// # Errors
/// [`EvalError::Io`] when the file exists but cannot be read (exit 3). A
/// missing file is `Ok(None)` — the gate answers INCONCLUSIVE on it, like
/// on any report without a parseable failure-rate line.
pub fn load_failure_rate(path: &Path) -> Result<Option<BaselineFailureRate>, EvalError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(parse_failure_rate(&text)),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(EvalError::Io {
            action: "read",
            path: path.to_path_buf(),
            source,
        }),
    }
}

#[cfg(test)]
mod tests {
    // Tests use unwrap/expect for setup and asserts; a panic fails the test (tracked in #87).
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{BaselineFailureRate, load_failure_rate, parse_failure_rate};

    /// The Phase 1 tracked report records the rate on the gate-table row
    /// with a free-text parenthetical.
    #[test]
    fn the_phase_1_report_row_parses_with_its_note_parenthetical() {
        let report = "\
# Phase 1 gate report — pilot — 2026-11-13

| Gate | Measured | Threshold | Phase | Status |
|---|---|---|---|---|
| Retrieval failures | 0.000 (M4 baseline pending) | −49% vs the M4 baseline | 2 | INCONCLUSIVE |
";
        let baseline = parse_failure_rate(report).unwrap();
        assert_eq!(baseline.rate, 0.0);
    }

    /// A generated report's raw counts retain the unrounded rate.
    #[test]
    fn a_generated_row_parses_its_rate_behind_the_counts() {
        let report = "| Retrieval failures | 0.021 (1/48) | −49% vs the Phase 1 gate baseline | 2 | FAIL |\n";
        let baseline = parse_failure_rate(report).unwrap();
        assert_eq!(baseline.rate, 1.0 / 48.0);
    }

    /// Without the gate-table row, the metrics line carries the rate.
    #[test]
    fn the_metrics_line_parses_when_the_gate_row_is_absent() {
        let report = "\
## Metrics

| Metric | Value |
|---|---|
| hit@5 | 1.000 (39/39) |
| failure rate | 0.104 (5/48) |
";
        let baseline = parse_failure_rate(report).unwrap();
        assert_eq!(baseline.rate, 5.0 / 48.0);
    }

    /// The gate-table row wins when both carriers appear.
    #[test]
    fn the_gate_row_wins_over_the_metrics_line() {
        let report = "\
| Retrieval failures | 0.100 (5/50) | −49% | 2 | FAIL |
| failure rate | 0.300 (15/50) |
";
        let baseline = parse_failure_rate(report).unwrap();
        assert_eq!(baseline.rate, 0.100);
    }

    /// A report without either carrier yields no baseline.
    #[test]
    fn a_report_without_the_line_yields_none() {
        assert_eq!(parse_failure_rate("# no gate table here\n"), None);
    }

    /// A value cell that does not start with a parseable number yields no
    /// baseline: the gate goes INCONCLUSIVE instead of guessing.
    #[test]
    fn a_malformed_number_yields_none() {
        assert_eq!(
            parse_failure_rate("| Retrieval failures | pending | −49% | 2 | PASS |"),
            None
        );
        assert_eq!(
            parse_failure_rate("| Retrieval failures | . . . | −49% | 2 | PASS |"),
            None
        );
    }

    #[test]
    fn small_nonzero_counts_do_not_round_the_baseline_to_zero() {
        let report = "| Retrieval failures | 0.000 (1/5000) | −49% | 2 | FAIL |";
        assert_eq!(parse_failure_rate(report).unwrap().rate, 1.0 / 5000.0);
    }

    #[test]
    fn unrepresentable_decimal_baselines_are_rejected() {
        for value in [
            format!("0.{}1", "0".repeat(38)),
            format!("0.{}1", "0".repeat(400)),
        ] {
            let report = format!("| Retrieval failures | {value} | threshold | 2 | FAIL |");
            assert_eq!(parse_failure_rate(&report), None, "{value}");
        }
    }

    #[test]
    fn invalid_counts_and_out_of_range_rates_are_rejected() {
        for value in [
            "0.000 (0/0)",
            "0.000 (2/1)",
            "0.000 (x/1)",
            "0.000 (1/2",
            "-0.1",
            "1.1",
        ] {
            let report = format!("| Retrieval failures | {value} | threshold | 2 | FAIL |");
            assert_eq!(parse_failure_rate(&report), None, "{value}");
        }
    }

    /// A missing baseline report is `Ok(None)`; a report that exists but
    /// cannot be read (a directory here) is the Io error, exit 3.
    #[test]
    fn a_missing_report_is_none_and_an_unreadable_one_is_io() {
        use crate::error::EvalError;
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope").join("report.md");
        assert_eq!(load_failure_rate(&missing).unwrap(), None);
        std::fs::create_dir(dir.path().join("dir-report")).unwrap();
        let err = load_failure_rate(&dir.path().join("dir-report")).unwrap_err();
        assert!(matches!(err, EvalError::Io { action: "read", .. }), "{err}");
        assert_eq!(err.exit_code(), 3);
    }

    /// The loaded struct carries what the gate needs: the rate.
    #[test]
    fn load_reads_the_tracked_file_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(
            &path,
            "| Retrieval failures | 0.000 (0/48) | t | 2 | PASS |",
        )
        .unwrap();
        assert_eq!(
            load_failure_rate(&path).unwrap(),
            Some(BaselineFailureRate {
                rate: 0.0,
                ratio: Some((0, 48))
            })
        );
    }
}
