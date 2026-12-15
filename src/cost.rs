//! The cost view: where a suite's time goes, per test function and per
//! marker.
//!
//! Suite bloat rarely shows in the per-item `slowest_tests`: it hides in a
//! parametrized function whose single cases look cheap but are many, and in
//! fixture setup that dwarfs the call. This module sums pytest's per-item
//! durations (setup, call and teardown) over each function's cases, flags
//! functions whose time is nearly all setup, and works out the share of the
//! measured time that carries a given marker.
//!
//! pytest reports no per-fixture timing, so there is no per-fixture total:
//! a fixture's cost shows only as the `setup` time of the tests requesting
//! it.

use std::collections::{BTreeMap, BTreeSet};

use crate::{CostlyFunction, MarkerShare, SlowTest, TestRecord};

/// Cap on `suite.costly_functions`, matching `slowest_tests`.
pub const COSTLY_FUNCTIONS_CAP: usize = 20;

/// A function is setup-dominated when at least this share of its summed
/// time is spent in setup …
pub const SETUP_DOMINATED_SHARE: f64 = 0.8;

/// … its mean call per case is under this many seconds (the test body
/// itself checks something cheap) …
pub const SETUP_DOMINATED_MAX_MEAN_CALL_SECONDS: f64 = 0.05;

/// … and its setup adds up to at least this many seconds.
///
/// Without the floor, every test requesting a millisecond fixture such as `tmp_path`
/// would qualify: its share is high, but there is nothing worth saving.
pub const SETUP_DOMINATED_MIN_SETUP_SECONDS: f64 = 0.1;

/// The test function a pytest item belongs to: its nodeid with a trailing
/// `[...]` case id removed. The bracket is searched for after the first
/// `::`, so a `[` in a directory name is left alone.
pub fn function_nodeid(nodeid: &str) -> &str {
    if !nodeid.ends_with(']') {
        return nodeid;
    }
    let Some(sep) = nodeid.find("::") else {
        return nodeid;
    };
    match nodeid[sep..].find('[') {
        Some(open) => &nodeid[..sep + open],
        None => nodeid,
    }
}

/// Whether a function's time is setup it pays for a cheap check: the
/// signature of a pure fact tested through a costly fixture. See the three
/// `SETUP_DOMINATED_*` constants.
pub fn is_setup_dominated(f: &CostlyFunction) -> bool {
    if f.case_count == 0 {
        return false;
    }
    let mean_call = f.call_seconds / f.case_count as f64;
    f.setup_share >= SETUP_DOMINATED_SHARE
        && mean_call < SETUP_DOMINATED_MAX_MEAN_CALL_SECONDS
        && f.setup_seconds >= SETUP_DOMINATED_MIN_SETUP_SECONDS
}

/// Sum the measured items per test function, rank by total time
/// descending (ties by nodeid), and keep the first `cap`.
pub fn costly_functions(cases: &[SlowTest], cap: usize) -> Vec<CostlyFunction> {
    let mut by_function: BTreeMap<&str, CostlyFunction> = BTreeMap::new();
    for case in cases {
        let nodeid = function_nodeid(&case.nodeid);
        let f = by_function.entry(nodeid).or_insert_with(|| CostlyFunction {
            nodeid: nodeid.to_string(),
            case_count: 0,
            total_seconds: 0.0,
            setup_seconds: 0.0,
            call_seconds: 0.0,
            teardown_seconds: 0.0,
            setup_share: 0.0,
            setup_dominated: false,
        });
        f.case_count += 1;
        f.total_seconds += case.seconds;
        f.setup_seconds += case.setup_seconds;
        f.call_seconds += case.call_seconds;
        f.teardown_seconds += case.teardown_seconds;
    }
    let mut ranked: Vec<CostlyFunction> = by_function
        .into_values()
        .map(|mut f| {
            f.setup_share =
                if f.total_seconds > 0.0 { f.setup_seconds / f.total_seconds } else { 0.0 };
            f.setup_dominated = is_setup_dominated(&f);
            f
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.total_seconds.total_cmp(&a.total_seconds).then_with(|| a.nodeid.cmp(&b.nodeid))
    });
    ranked.truncate(cap);
    ranked
}

/// The share of the measured time spent in the items `selected` names.
///
/// `selected` is `None` when the marker collection failed; `cases` is empty
/// when the durations run did. Only measured items are counted when there
/// are any, so a selection narrowed by the user's own `--pytest-args`
/// (`-m`, `-k`) does not count tests that never ran; with nothing measured,
/// `test_count` is the collected selection.
pub fn marker_share(
    marker: &str,
    cases: &[SlowTest],
    selected: Option<&BTreeSet<String>>,
) -> MarkerShare {
    let Some(ids) = selected else {
        return MarkerShare {
            marker: marker.to_string(),
            test_count: None,
            seconds: None,
            runtime_share: None,
        };
    };
    if cases.is_empty() {
        return MarkerShare {
            marker: marker.to_string(),
            test_count: Some(ids.len() as u64),
            seconds: None,
            runtime_share: None,
        };
    }
    // `fold` from `0.0`, not `sum`: an empty `f64` sum is `-0.0`, which
    // would print as `-0.0%`.
    let total = cases.iter().fold(0.0, |acc, c| acc + c.seconds);
    let carrying: Vec<&SlowTest> = cases.iter().filter(|c| ids.contains(&c.nodeid)).collect();
    let seconds = carrying.iter().fold(0.0, |acc, c| acc + c.seconds);
    MarkerShare {
        marker: marker.to_string(),
        test_count: Some(carrying.len() as u64),
        seconds: Some(seconds),
        runtime_share: (total > 0.0).then(|| seconds / total),
    }
}

/// Test functions ranked by their static case count, for a run that
/// measured nothing.
///
/// Counts above 1 descending, then the functions whose count could not be
/// read. Ties by nodeid. A count is a number of cases, not time.
pub fn by_static_case_count(tests: &[TestRecord]) -> Vec<&TestRecord> {
    let mut grids: Vec<&TestRecord> =
        tests.iter().filter(|t| t.static_case_count.is_none_or(|n| n > 1)).collect();
    // `None` sorts first under `Option`'s order; reverse it so unknown
    // counts land after every known one.
    grids.sort_by(|a, b| {
        let rank = |t: &TestRecord| t.static_case_count.map_or(0, |n| n.saturating_add(1));
        rank(b).cmp(&rank(a)).then_with(|| a.nodeid.cmp(&b.nodeid))
    });
    grids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case(nodeid: &str, setup: f64, call: f64, teardown: f64) -> SlowTest {
        SlowTest {
            nodeid: nodeid.to_string(),
            seconds: setup + call + teardown,
            setup_seconds: setup,
            call_seconds: call,
            teardown_seconds: teardown,
        }
    }

    #[test]
    fn function_nodeid_strips_only_the_case_id() {
        assert_eq!(function_nodeid("tests/a.py::test_x[1-2]"), "tests/a.py::test_x");
        assert_eq!(function_nodeid("tests/a.py::T::test_x[a b]"), "tests/a.py::T::test_x");
        assert_eq!(function_nodeid("tests/a.py::test_x"), "tests/a.py::test_x");
        assert_eq!(function_nodeid("tests/[odd]/a.py::test_x"), "tests/[odd]/a.py::test_x");
        assert_eq!(function_nodeid("tests/a.py::test_x[a[0]]"), "tests/a.py::test_x");
    }

    #[test]
    fn many_cheap_cases_outrank_one_slow_test() {
        let mut cases: Vec<SlowTest> =
            (0..64).map(|i| case(&format!("tests/a.py::test_grid[{i}]"), 0.3, 0.01, 0.0)).collect();
        cases.push(case("tests/a.py::test_slow", 0.0, 5.0, 0.0));
        let ranked = costly_functions(&cases, COSTLY_FUNCTIONS_CAP);
        assert_eq!(ranked[0].nodeid, "tests/a.py::test_grid");
        assert_eq!(ranked[0].case_count, 64);
        let expected_total: f64 = 64.0 * 0.31;
        assert!((ranked[0].total_seconds - expected_total).abs() < 1e-9);
        let expected_setup: f64 = 64.0 * 0.3;
        assert!((ranked[0].setup_seconds - expected_setup).abs() < 1e-9);
        assert!((ranked[0].setup_share - 0.3 / 0.31).abs() < 1e-9);
        assert!(ranked[0].setup_dominated);
        assert_eq!(ranked[1].nodeid, "tests/a.py::test_slow");
        assert!(!ranked[1].setup_dominated);
    }

    #[test]
    fn costly_functions_are_capped() {
        let cases: Vec<SlowTest> =
            (0..5).map(|i| case(&format!("tests/a.py::t{i}"), 0.0, f64::from(i), 0.0)).collect();
        let ranked = costly_functions(&cases, 2);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].nodeid, "tests/a.py::t4");
    }

    fn function(cases: u64, setup: f64, call: f64) -> CostlyFunction {
        let total = setup + call;
        CostlyFunction {
            nodeid: "tests/a.py::t".to_string(),
            case_count: cases,
            total_seconds: total,
            setup_seconds: setup,
            call_seconds: call,
            teardown_seconds: 0.0,
            setup_share: setup / total,
            setup_dominated: false,
        }
    }

    #[test]
    fn setup_dominated_thresholds_are_pinned() {
        assert!((SETUP_DOMINATED_SHARE - 0.8).abs() < f64::EPSILON);
        assert!((SETUP_DOMINATED_MAX_MEAN_CALL_SECONDS - 0.05).abs() < f64::EPSILON);
        assert!((SETUP_DOMINATED_MIN_SETUP_SECONDS - 0.1).abs() < f64::EPSILON);
    }

    #[test]
    fn setup_dominated_needs_share_cheap_call_and_the_floor() {
        // At the share boundary: 0.8 qualifies.
        assert!(is_setup_dominated(&function(10, 0.8, 0.2 - 1e-12)));
        // Share just under.
        assert!(!is_setup_dominated(&function(10, 0.79, 0.21)));
        // Mean call per case at the bound does not qualify; under does.
        assert!(!is_setup_dominated(&function(1, 1.0, 0.05)));
        assert!(is_setup_dominated(&function(2, 1.0, 0.09)));
        // A cheap fixture is not worth flagging.
        assert!(!is_setup_dominated(&function(10, 0.09, 0.001)));
    }

    #[test]
    fn marker_share_sums_the_selected_items() {
        let cases = vec![
            case("tests/a.py::t_db[1]", 0.5, 0.1, 0.0),
            case("tests/a.py::t_db[2]", 0.3, 0.1, 0.0),
            case("tests/a.py::t_fast", 0.0, 1.0, 0.0),
        ];
        let selected: BTreeSet<String> = ["tests/a.py::t_db[1]", "tests/a.py::t_db[2]"]
            .iter()
            .map(ToString::to_string)
            .collect();
        let share = marker_share("db", &cases, Some(&selected));
        assert_eq!(share.test_count, Some(2));
        assert!((share.seconds.unwrap() - 1.0).abs() < 1e-9);
        assert!((share.runtime_share.unwrap() - 0.5).abs() < 1e-9);
    }

    #[test]
    fn a_marker_selecting_nothing_is_a_positive_zero() {
        let cases = vec![case("tests/a.py::t", 0.0, 1.0, 0.0)];
        let share = marker_share("none", &cases, Some(&BTreeSet::new()));
        assert_eq!(share.test_count, Some(0));
        assert!(share.seconds.unwrap().is_sign_positive());
        assert!(share.runtime_share.unwrap().is_sign_positive());
    }

    #[test]
    fn marker_share_counts_only_measured_items() {
        // `t_db[2]` carries the marker but the user's own `-m` kept it out
        // of the durations run: it is not part of the measured share.
        let cases = vec![case("tests/a.py::t_db[1]", 0.0, 1.0, 0.0)];
        let selected: BTreeSet<String> = ["tests/a.py::t_db[1]", "tests/a.py::t_db[2]"]
            .iter()
            .map(ToString::to_string)
            .collect();
        let share = marker_share("db", &cases, Some(&selected));
        assert_eq!(share.test_count, Some(1));
    }

    #[test]
    fn marker_share_has_no_ratio_when_nothing_took_time() {
        let cases = vec![case("tests/a.py::t", 0.0, 0.0, 0.0)];
        let selected = BTreeSet::from(["tests/a.py::t".to_string()]);
        let share = marker_share("db", &cases, Some(&selected));
        assert_eq!(share.seconds, Some(0.0));
        assert_eq!(share.runtime_share, None);
    }

    #[test]
    fn marker_share_is_null_when_a_run_failed() {
        let cases = vec![case("tests/a.py::t", 0.0, 1.0, 0.0)];
        let failed = marker_share("db", &cases, None);
        assert_eq!((failed.test_count, failed.seconds, failed.runtime_share), (None, None, None));
        let selected = BTreeSet::from(["tests/a.py::t".to_string()]);
        let unmeasured = marker_share("db", &[], Some(&selected));
        assert_eq!(unmeasured.test_count, Some(1));
        assert_eq!((unmeasured.seconds, unmeasured.runtime_share), (None, None));
    }
}
