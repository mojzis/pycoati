//! The cost view: where a suite's time goes, per test function and per
//! marker.
//!
//! Suite bloat rarely shows in the per-item `slowest_tests`: it hides in a
//! parametrized function whose single cases look cheap but are many, and in
//! fixture setup that dwarfs the call. This module sums pytest's per-item
//! durations (setup, call and teardown) over each function's cases, flags
//! grids whose time is nearly all fixture work (setup plus teardown), and
//! works out the share of the measured time that carries a given marker.
//!
//! pytest reports no per-fixture timing, so there is no per-fixture total:
//! a fixture's cost shows only as the `setup` and `teardown` time of the
//! tests requesting it. pytest also prints durations to the hundredth of a
//! second, so anything under [`DURATION_RESOLUTION_SECONDS`] is noise.

use std::collections::{BTreeMap, BTreeSet};

use std::fmt::Write as _;

use crate::{CostlyFunction, MarkerShare, SlowTest, Suite, TestRecord};

/// Cap on `suite.costly_functions`, matching `slowest_tests`.
pub const COSTLY_FUNCTIONS_CAP: usize = 20;

/// pytest's `--durations` report prints seconds with two decimals.
pub const DURATION_RESOLUTION_SECONDS: f64 = 0.01;

/// The text views leave out costly functions whose total is under this:
/// five ticks of [`DURATION_RESOLUTION_SECONDS`], below which the ranking
/// is mostly rounding. The JSON keeps them.
pub const COSTLY_ROW_MIN_SECONDS: f64 = 0.05;

/// A function is fixture-dominated when it has at least this many cases …
///
/// A cheap fact repeated through a costly fixture is a grid. A single test
/// with a slow setup is usually warm-up or a module- or session-scoped
/// fixture landing on the first test that requests it, and which test that
/// is changes between runs.
pub const FIXTURE_DOMINATED_MIN_CASES: u64 = 2;

/// … at least this share of its summed time is fixture work, setup plus
/// teardown (`fixture_share`) …
pub const FIXTURE_DOMINATED_SHARE: f64 = 0.8;

/// … its mean call per case is under this many seconds (the test body
/// itself checks something cheap) …
pub const FIXTURE_DOMINATED_MAX_MEAN_CALL_SECONDS: f64 = 0.05;

/// … and its setup plus teardown adds up to at least this many seconds.
///
/// Without the floor, every grid requesting a millisecond fixture such as
/// `tmp_path` would qualify: its share is high, but there is nothing worth
/// saving.
pub const FIXTURE_DOMINATED_MIN_FIXTURE_SECONDS: f64 = 0.1;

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

/// Whether a function's time is fixture work it pays, case after case, for
/// a cheap check: the signature of a pure fact tested through a costly
/// fixture. See the four `FIXTURE_DOMINATED_*` constants.
pub fn is_fixture_dominated(f: &CostlyFunction) -> bool {
    if f.case_count < FIXTURE_DOMINATED_MIN_CASES {
        return false;
    }
    let mean_call = f.call_seconds / f.case_count as f64;
    f.fixture_share >= FIXTURE_DOMINATED_SHARE
        && mean_call < FIXTURE_DOMINATED_MAX_MEAN_CALL_SECONDS
        && f.setup_seconds + f.teardown_seconds >= FIXTURE_DOMINATED_MIN_FIXTURE_SECONDS
}

/// Summed time of every measured item, and the part of it spent in setup
/// and teardown: `(measured_seconds, fixture_seconds)`. `None` when nothing
/// was measured.
pub fn suite_totals(cases: &[SlowTest]) -> Option<(f64, f64)> {
    if cases.is_empty() {
        return None;
    }
    // `fold` from `0.0`, not `sum`: see `marker_share`.
    let measured = cases.iter().fold(0.0, |acc, c| acc + c.seconds);
    let fixture = cases.iter().fold(0.0, |acc, c| acc + c.setup_seconds + c.teardown_seconds);
    Some((measured, fixture))
}

/// Sum the measured items per test function, rank by total time
/// descending (ties by nodeid), and keep the first `cap` plus every
/// fixture-dominated one past them.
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
            fixture_share: 0.0,
            fixture_dominated: false,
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
            let share =
                |part: f64| if f.total_seconds > 0.0 { part / f.total_seconds } else { 0.0 };
            f.setup_share = share(f.setup_seconds);
            f.fixture_share = share(f.setup_seconds + f.teardown_seconds);
            f.fixture_dominated = is_fixture_dominated(&f);
            f
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.total_seconds.total_cmp(&a.total_seconds).then_with(|| a.nodeid.cmp(&b.nodeid))
    });
    // The first `cap`, plus every fixture-dominated function past them: a
    // flagged grid just under the cap would otherwise drop out of the list
    // on a run where it ranks 21st, and the flagged set would change with
    // it.
    let mut kept = 0;
    ranked.retain(|f| {
        kept += 1;
        kept <= cap || f.fixture_dominated
    });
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

/// The costly functions a text view lists: those at or over
/// [`COSTLY_ROW_MIN_SECONDS`], and how many fell under it.
pub fn shown_costly(functions: &[CostlyFunction]) -> (Vec<&CostlyFunction>, usize) {
    let (shown, hidden): (Vec<&CostlyFunction>, Vec<&CostlyFunction>) =
        functions.iter().partition(|f| f.total_seconds >= COSTLY_ROW_MIN_SECONDS);
    (shown, hidden.len())
}

/// How much of the measured time the listed functions explain, and how
/// much of it is fixture work at all.
///
/// `top 3 = 28.0% of measured test time; fixture setup+teardown 15.0% of
/// it`. `None` when nothing was measured.
pub fn coverage_text(shown: &[&CostlyFunction], suite: &Suite) -> Option<String> {
    let measured = suite.measured_seconds.filter(|m| *m > 0.0)?;
    let listed = shown.iter().fold(0.0, |acc, f| acc + f.total_seconds);
    let mut text =
        format!("top {} = {:.1}% of measured test time", shown.len(), listed / measured * 100.0);
    if let Some(fixture) = suite.fixture_seconds {
        let _ = write!(text, "; fixture setup+teardown {:.1}% of it", fixture / measured * 100.0);
    }
    Some(text)
}

/// One marker's share in words: `62.0% of measured test time, 885 tests`,
/// or what kept it from being one.
pub fn marker_share_text(share: &MarkerShare) -> String {
    match (share.test_count, share.runtime_share) {
        (None, _) => "not measured (the pytest -m collection failed)".to_string(),
        (Some(0), _) => "no tests carry this marker".to_string(),
        (Some(n), Some(s)) => format!("{:.1}% of measured test time, {n} tests", s * 100.0),
        (Some(n), None) => format!("{n} tests, time not measured"),
    }
}

/// The parametrized test functions of a run that measured nothing, by
/// their static case count.
pub struct StaticGrids<'a> {
    /// Counts above 1, descending, ties by nodeid. A count is a number of
    /// cases, not time.
    pub counted: Vec<(u64, &'a TestRecord)>,
    /// Functions whose count could not be read, by nodeid. Their grids are
    /// often the largest (built by a comprehension or a call), so they are
    /// kept apart rather than ranked below the smallest known one.
    pub unknown: Vec<&'a TestRecord>,
}

/// Split `tests` into counted grids and grids of unknown size.
pub fn static_grids(tests: &[TestRecord]) -> StaticGrids<'_> {
    let mut counted: Vec<(u64, &TestRecord)> = tests
        .iter()
        .filter_map(|t| t.static_case_count.filter(|n| *n > 1).map(|n| (n, t)))
        .collect();
    counted.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.nodeid.cmp(&b.1.nodeid)));
    let mut unknown: Vec<&TestRecord> =
        tests.iter().filter(|t| t.static_case_count.is_none()).collect();
    unknown.sort_by(|a, b| a.nodeid.cmp(&b.nodeid));
    StaticGrids { counted, unknown }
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
        assert!(ranked[0].fixture_dominated);
        assert_eq!(ranked[1].nodeid, "tests/a.py::test_slow");
        assert!(!ranked[1].fixture_dominated);
    }

    #[test]
    fn costly_functions_are_capped() {
        let cases: Vec<SlowTest> =
            (0..5).map(|i| case(&format!("tests/a.py::t{i}"), 0.0, f64::from(i), 0.0)).collect();
        let ranked = costly_functions(&cases, 2);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].nodeid, "tests/a.py::t4");
    }

    #[test]
    fn a_fixture_dominated_grid_past_the_cap_is_kept() {
        let mut cases: Vec<SlowTest> =
            (0..3).map(|i| case(&format!("tests/a.py::slow{i}"), 0.0, 5.0, 0.0)).collect();
        cases.extend((0..24).map(|i| case(&format!("tests/a.py::grid[{i}]"), 0.04, 0.0, 0.0)));
        cases.push(case("tests/a.py::plain", 0.0, 0.5, 0.0));
        let ranked = costly_functions(&cases, 2);
        let ids: Vec<&str> = ranked.iter().map(|f| f.nodeid.as_str()).collect();
        assert_eq!(ids, vec!["tests/a.py::slow0", "tests/a.py::slow1", "tests/a.py::grid"]);
        assert!(ranked[2].fixture_dominated);
    }

    fn function(cases: u64, setup: f64, call: f64, teardown: f64) -> CostlyFunction {
        let total = setup + call + teardown;
        CostlyFunction {
            nodeid: "tests/a.py::t".to_string(),
            case_count: cases,
            total_seconds: total,
            setup_seconds: setup,
            call_seconds: call,
            teardown_seconds: teardown,
            setup_share: setup / total,
            fixture_share: (setup + teardown) / total,
            fixture_dominated: false,
        }
    }

    #[test]
    fn fixture_dominated_thresholds_are_pinned() {
        assert_eq!(FIXTURE_DOMINATED_MIN_CASES, 2);
        assert!((FIXTURE_DOMINATED_SHARE - 0.8).abs() < f64::EPSILON);
        assert!((FIXTURE_DOMINATED_MAX_MEAN_CALL_SECONDS - 0.05).abs() < f64::EPSILON);
        assert!((FIXTURE_DOMINATED_MIN_FIXTURE_SECONDS - 0.1).abs() < f64::EPSILON);
        assert!((COSTLY_ROW_MIN_SECONDS - 0.05).abs() < f64::EPSILON);
    }

    #[test]
    fn fixture_dominated_needs_share_cheap_call_and_the_floor() {
        // At the share boundary: 0.8 qualifies.
        assert!(is_fixture_dominated(&function(10, 0.8, 0.2 - 1e-12, 0.0)));
        // Share just under.
        assert!(!is_fixture_dominated(&function(10, 0.79, 0.21, 0.0)));
        // Mean call per case at the bound does not qualify; under does.
        assert!(!is_fixture_dominated(&function(2, 1.0, 0.1, 0.0)));
        assert!(is_fixture_dominated(&function(2, 1.0, 0.09, 0.0)));
        // A cheap fixture is not worth flagging.
        assert!(!is_fixture_dominated(&function(10, 0.09, 0.001, 0.0)));
    }

    #[test]
    fn a_single_case_is_never_fixture_dominated() {
        // The false flags of the run-6 lab: one test, ~0.12 s of setup
        // (warm-up, or a session fixture landing on it), a trivial call.
        assert!(!is_fixture_dominated(&function(1, 0.12, 0.001, 0.0)));
        assert!(!is_fixture_dominated(&function(1, 5.0, 0.001, 0.0)));
    }

    #[test]
    fn teardown_counts_toward_the_fixture_share() {
        // 68% teardown, as introspect's loopback-host grid: setup alone is
        // far under the share, setup plus teardown is over it.
        let f = function(6, 0.3, 0.02, 1.32);
        assert!(f.setup_share < FIXTURE_DOMINATED_SHARE);
        assert!(is_fixture_dominated(&f));
        let cases: Vec<SlowTest> =
            (0..6).map(|i| case(&format!("tests/a.py::t[{i}]"), 0.05, 0.003, 0.22)).collect();
        let ranked = costly_functions(&cases, COSTLY_FUNCTIONS_CAP);
        assert!((ranked[0].fixture_share - 0.27 / 0.273).abs() < 1e-9);
        assert!(ranked[0].fixture_dominated);
    }

    #[test]
    fn suite_totals_split_fixture_work_from_the_rest() {
        let cases =
            vec![case("tests/a.py::a", 1.0, 2.0, 0.5), case("tests/a.py::b", 0.0, 0.5, 0.0)];
        let (measured, fixture) = suite_totals(&cases).expect("measured");
        assert!((measured - 4.0).abs() < 1e-9);
        assert!((fixture - 1.5).abs() < 1e-9);
        assert_eq!(suite_totals(&[]), None);
    }

    #[test]
    fn marker_share_text_says_what_was_measured() {
        let share = |count, runtime| MarkerShare {
            marker: "db".to_string(),
            test_count: count,
            seconds: None,
            runtime_share: runtime,
        };
        assert_eq!(
            marker_share_text(&share(Some(885), Some(0.62))),
            "62.0% of measured test time, 885 tests"
        );
        assert_eq!(marker_share_text(&share(Some(0), Some(0.0))), "no tests carry this marker");
        assert_eq!(
            marker_share_text(&share(None, None)),
            "not measured (the pytest -m collection failed)"
        );
        assert_eq!(marker_share_text(&share(Some(3), None)), "3 tests, time not measured");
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
