//! Pure budget-bounded binary bisection for isolating failing units from a
//! failing combined-test set.

use crate::merge::plan::model::{PrRef, UnitFailure};

use super::TestRunnerError;

/// Result of bisecting a failing combination of units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BisectOutcome {
    pub failing_units: Vec<UnitFailure>,
    pub tests_run: usize,
    pub budget_exhausted: bool,
}

/// Pure binary split of `units` into left and right halves for bisection.
#[must_use]
pub fn split_for_bisect(units: &[PrRef]) -> (Vec<PrRef>, Vec<PrRef>) {
    let mid = units.len() / 2;
    (units[..mid].to_vec(), units[mid..].to_vec())
}

/// Pure budget-bounded bisection that isolates failing units from a failing
/// combination, calling `test_subset` (`true` = pass, `false` = fail) at most
/// `max_tests` times.
///
/// # Errors
///
/// Propagates any [`TestRunnerError`] returned by `test_subset`.
pub fn bisect_failing_units<F>(
    units: &[PrRef],
    max_tests: usize,
    test_subset: &mut F,
) -> Result<BisectOutcome, TestRunnerError>
where
    F: FnMut(&[PrRef]) -> Result<bool, TestRunnerError>,
{
    if units.is_empty() {
        return Ok(BisectOutcome {
            failing_units: Vec::new(),
            tests_run: 0,
            budget_exhausted: false,
        });
    }

    if units.len() == 1 {
        return Ok(BisectOutcome {
            failing_units: vec![UnitFailure {
                unit: units[0].clone(),
                reason: Some("sole unit in failing combination".to_owned()),
            }],
            tests_run: 0,
            budget_exhausted: false,
        });
    }

    bisect_recursive(units, max_tests, 0, test_subset)
}

fn bisect_recursive<F>(
    units: &[PrRef],
    budget: usize,
    tests_so_far: usize,
    test_subset: &mut F,
) -> Result<BisectOutcome, TestRunnerError>
where
    F: FnMut(&[PrRef]) -> Result<bool, TestRunnerError>,
{
    if units.len() == 1 {
        return Ok(BisectOutcome {
            failing_units: vec![UnitFailure {
                unit: units[0].clone(),
                reason: Some("isolated by combined-test bisection".to_owned()),
            }],
            tests_run: tests_so_far,
            budget_exhausted: false,
        });
    }

    if tests_so_far >= budget {
        return Ok(BisectOutcome {
            failing_units: budget_exhausted_failures(units),
            tests_run: tests_so_far,
            budget_exhausted: true,
        });
    }

    let (left, right) = split_for_bisect(units);
    let left_passed = test_subset(&left)?;
    let after_left = tests_so_far + 1;

    if !left_passed {
        return bisect_recursive(&left, budget, after_left, test_subset);
    }

    if after_left >= budget {
        return Ok(BisectOutcome {
            failing_units: budget_exhausted_failures(units),
            tests_run: after_left,
            budget_exhausted: true,
        });
    }

    let right_passed = test_subset(&right)?;
    let after_right = after_left + 1;

    if !right_passed {
        return bisect_recursive(&right, budget, after_right, test_subset);
    }

    // Both halves pass independently -> interaction failure across units.
    Ok(BisectOutcome {
        failing_units: units
            .iter()
            .map(|unit| UnitFailure {
                unit: unit.clone(),
                reason: Some("interaction failure between passing halves".to_owned()),
            })
            .collect(),
        tests_run: after_right,
        budget_exhausted: false,
    })
}

pub(super) fn budget_exhausted_failures(units: &[PrRef]) -> Vec<UnitFailure> {
    units
        .iter()
        .map(|unit| UnitFailure {
            unit: unit.clone(),
            reason: Some("bisection budget exhausted".to_owned()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bisects_failing_unit_within_budget() -> Result<(), Box<dyn std::error::Error>> {
        let units = vec![
            PrRef::parse("nhooey/repo#1")?,
            PrRef::parse("nhooey/repo#2")?,
            PrRef::parse("nhooey/repo#3")?,
            PrRef::parse("nhooey/repo#4")?,
        ];
        let bad = PrRef::parse("nhooey/repo#3")?;

        let outcome = bisect_failing_units(&units, 6, &mut |subset| Ok(!subset.contains(&bad)))?;
        assert!(!outcome.budget_exhausted);
        assert_eq!(outcome.failing_units.len(), 1);
        assert_eq!(outcome.failing_units[0].unit, bad);
        Ok(())
    }

    #[test]
    fn stops_bisection_cleanly_when_budget_exhausted() -> Result<(), Box<dyn std::error::Error>> {
        let units = vec![
            PrRef::parse("nhooey/repo#1")?,
            PrRef::parse("nhooey/repo#2")?,
            PrRef::parse("nhooey/repo#3")?,
            PrRef::parse("nhooey/repo#4")?,
        ];
        let outcome = bisect_failing_units(&units, 1, &mut |_| Ok(false))?;
        assert!(outcome.budget_exhausted);
        assert_eq!(outcome.tests_run, 1);
        assert_eq!(outcome.failing_units.len(), 2);
        assert!(outcome.failing_units.iter().all(|f| {
            f.reason
                .as_deref()
                .is_some_and(|r| r.contains("budget exhausted"))
        }));
        Ok(())
    }

    #[test]
    fn bisects_interaction_failure_between_passing_halves() -> Result<(), Box<dyn std::error::Error>>
    {
        let units = vec![
            PrRef::parse("nhooey/repo#1")?,
            PrRef::parse("nhooey/repo#2")?,
        ];
        let outcome = bisect_failing_units(&units, 4, &mut |subset| Ok(subset.len() < 2))?;
        assert!(!outcome.budget_exhausted);
        assert_eq!(outcome.tests_run, 2);
        assert_eq!(outcome.failing_units.len(), 2);
        assert!(outcome.failing_units.iter().all(|f| {
            f.reason
                .as_deref()
                .is_some_and(|r| r.contains("interaction failure"))
        }));
        Ok(())
    }
}
