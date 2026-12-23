//! Compact plain-text view of an [`crate::Inventory`], for briefing an agent.
//!
//! The JSON inventory is too large to paste into a prompt; this is the part of
//! it that picks the work. Per project (or workspace member): the suite
//! figures and what actually ran, the suspicious shortlist with scores, the
//! slow tests, and the accept entries that have gone stale.
//!
//! Pure function, like [`crate::pretty`]: no I/O, no color. It carries no
//! evidence — an agent confirming a finding still reads the JSON.
//!
//! ```text
//! pycoati summary — <basename>                 # or `<basename> (<project name>)`
//! tests 42, runtime 3.42s, coverage 87.50%, ran_pytest true, ran_coverage true
//! top suspicious tests (2):
//!   0.85  tests/test_a.py::test_one
//!   0.40  tests/test_a.py::test_two
//! slowest tests, 1.00s and over (1):          # omitted when empty
//!   3.21s  tests/test_a.py::test_slow
//! costliest parametrized functions (1):       # 1.00s and over, or fixture-dominated
//!   19.84s  64 cases  fixture 97%  tests/test_a.py::test_grid  fixture-dominated
//! costly functions: top 3 = 80.1% of measured test time; fixture setup+teardown 64.0% of it
//! marker database: 62.0% of measured test time, 885 tests  # one per --cost-marker
//! stale accept entries (1):                    # omitted when empty
//!   tests/test_a.py::test_old — zero_asserts [unknown_test]
//! ```
//!
//! The two cost lines are omitted when empty. Without measured durations
//! they are replaced by `largest parametrize grids, static count (N):` and
//! `grid size unknown: N functions`.
//!
//! A workspace gets a `pycoati summary — <root> (N members)` title, then one
//! such block per member under a `## <member>` line.

use std::fmt::Write as _;

use crate::{Inventory, WorkspaceInventory};

/// At most this many functions are listed under "costliest functions".
const COSTLY_FUNCTIONS_SHOWN: usize = 5;

/// A test (or, summed over its cases, a test function) this slow or slower
/// is listed under "slowest tests" (or "costliest functions").
///
/// `suite.slowest_tests` is the 20 longest durations whatever they are, so on
/// a fast suite it is 20 tests of a few milliseconds. The floor keeps those
/// out of a view whose point is to be short.
const SLOW_TEST_SECONDS: f64 = 1.0;

/// Render one project's summary, title included.
pub fn render(inv: &Inventory) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "pycoati summary — {}", inv.project.display_name());
    render_body(&mut out, inv);
    out
}

/// Render a workspace summary: a title, then one block per member.
pub fn render_workspace(ws: &WorkspaceInventory) -> String {
    let mut out = String::new();
    let basename = ws.workspace_root.file_name().and_then(|n| n.to_str()).unwrap_or("workspace");
    let _ = writeln!(out, "pycoati summary — {basename} ({} members)", ws.members.len());
    for inv in &ws.members {
        let _ = writeln!(out, "\n## {}", inv.project.display_name());
        render_body(&mut out, inv);
    }
    out
}

fn render_body(out: &mut String, inv: &Inventory) {
    let or_na = |value: Option<String>| value.unwrap_or_else(|| "n/a".to_string());
    let _ = writeln!(
        out,
        "tests {}, runtime {}, coverage {}, ran_pytest {}, ran_coverage {}",
        or_na(inv.suite.test_count.map(|n| n.to_string())),
        or_na(inv.suite.runtime_seconds.map(|s| format!("{s:.2}s"))),
        or_na(inv.suite.line_coverage_pct.map(|c| format!("{c:.2}%"))),
        inv.tool.ran_pytest,
        inv.tool.ran_coverage,
    );

    let shortlist: Vec<_> = inv.shortlisted_tests().collect();
    let _ = writeln!(out, "top suspicious tests ({}):", shortlist.len());
    for test in shortlist {
        let _ = writeln!(out, "  {:.2}  {}", test.suspicion_score, test.nodeid);
    }

    let slow: Vec<_> =
        inv.suite.slowest_tests.iter().filter(|t| t.seconds >= SLOW_TEST_SECONDS).collect();
    if !slow.is_empty() {
        let _ = writeln!(out, "slowest tests, {SLOW_TEST_SECONDS:.2}s and over ({}):", slow.len());
        for test in slow {
            let _ = writeln!(out, "  {:.2}s  {}", test.seconds, test.nodeid);
        }
    }

    render_costly(out, inv);
    for share in &inv.suite.marker_shares {
        let _ = writeln!(out, "marker {}: {}", share.marker, crate::cost::marker_share_text(share));
    }

    let stale = &inv.accepted.stale;
    if !stale.is_empty() {
        let _ = writeln!(out, "stale accept entries ({}):", stale.len());
        for entry in stale {
            let _ = writeln!(out, "  {} — {} [{}]", entry.test, entry.signal, entry.status);
        }
    }
}

/// The cost lines. Measured: parametrized functions of 1 s and over, and
/// fixture-dominated ones whatever their total — a single-case function is
/// already under "slowest tests" — then what share of the measured time
/// the costly list explains. Not measured: the largest static grids.
fn render_costly(out: &mut String, inv: &Inventory) {
    if inv.suite.costly_functions.is_empty() {
        render_static_grids(out, inv);
        return;
    }
    let costly: Vec<_> = inv
        .suite
        .costly_functions
        .iter()
        .filter(|f| {
            (f.case_count > 1 && f.total_seconds >= SLOW_TEST_SECONDS) || f.fixture_dominated
        })
        .take(COSTLY_FUNCTIONS_SHOWN)
        .collect();
    if !costly.is_empty() {
        let _ = writeln!(out, "costliest parametrized functions ({}):", costly.len());
        for f in costly {
            let flag = if f.fixture_dominated { "  fixture-dominated" } else { "" };
            let _ = writeln!(
                out,
                "  {:.2}s  {} cases  fixture {:.0}%  {}{flag}",
                f.total_seconds,
                f.case_count,
                f.fixture_share * 100.0,
                f.nodeid
            );
        }
    }
    let (shown, _) = crate::cost::shown_costly(&inv.suite.costly_functions);
    if let Some(text) = crate::cost::coverage_text(&shown, &inv.suite) {
        let _ = writeln!(out, "costly functions: {text}");
    }
}

/// The largest grids by static case count, and how many could not be
/// counted.
fn render_static_grids(out: &mut String, inv: &Inventory) {
    let grids = crate::cost::static_grids(&inv.test_functions);
    if !grids.counted.is_empty() {
        let _ = writeln!(
            out,
            "largest parametrize grids, static count ({}):",
            grids.counted.len().min(COSTLY_FUNCTIONS_SHOWN)
        );
        for (n, t) in grids.counted.iter().take(COSTLY_FUNCTIONS_SHOWN) {
            let _ = writeln!(out, "  {n} cases  {}", t.nodeid);
        }
    }
    if !grids.unknown.is_empty() {
        let _ = writeln!(out, "grid size unknown: {} functions", grids.unknown.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Accepted, CostlyFunction, MarkerShare, Project, SlowTest, StaleAcceptance, Suite, SutCalls,
        TestRecord, ToolInfo, TopSuspicious,
    };
    use std::path::PathBuf;

    fn inventory(path: &str, name: &str) -> Inventory {
        Inventory {
            schema_version: "3".to_string(),
            project: Project { path: PathBuf::from(path), name: name.to_string() },
            suite: Suite {
                test_count: None,
                runtime_seconds: None,
                line_coverage_pct: None,
                slowest_tests: Vec::new(),
                costly_functions: Vec::new(),
                marker_shares: Vec::new(),
                measured_seconds: None,
                fixture_seconds: None,
                fixture_timings: None,
            },
            files: Vec::new(),
            test_functions: Vec::new(),
            sut_calls: SutCalls { by_name: Vec::new(), top_called: Vec::new() },
            top_suspicious: TopSuspicious { test_functions: Vec::new(), files: Vec::new() },
            accepted: Accepted::none(false),
            tool: ToolInfo::with_runtime(false, false),
        }
    }

    fn test_record(nodeid: &str, score: f64) -> TestRecord {
        TestRecord {
            nodeid: nodeid.to_string(),
            file: PathBuf::from("tests/x.py"),
            line: 1,
            assertion_count: 0,
            only_asserts_on_mock: false,
            mock_assertion_count: 0,
            patch_decorator_count: 0,
            patch_call_count: 0,
            mock_construction_count: 0,
            stubs_count: 0,
            setup_to_assertion_ratio: 0.0,
            external_verification_count: 0,
            helper_assertion_count: 0,
            called_names: Vec::new(),
            smell_hits: Vec::new(),
            suspicion_score: score,
            fingerprint: None,
            accepted_signals: Vec::new(),
            static_case_count: Some(1),
        }
    }

    fn slow(nodeid: &str, seconds: f64) -> SlowTest {
        SlowTest {
            nodeid: nodeid.to_string(),
            seconds,
            setup_seconds: 0.0,
            call_seconds: seconds,
            teardown_seconds: 0.0,
        }
    }

    fn costly(nodeid: &str, cases: u64, total: f64, share: f64, flagged: bool) -> CostlyFunction {
        CostlyFunction {
            nodeid: nodeid.to_string(),
            case_count: cases,
            total_seconds: total,
            setup_seconds: total * share,
            call_seconds: total * (1.0 - share),
            teardown_seconds: 0.0,
            setup_share: share,
            fixture_share: share,
            fixture_dominated: flagged,
        }
    }

    #[test]
    fn a_static_scan_with_no_findings_is_three_lines() {
        assert_eq!(
            render(&inventory("/work/demo", "demo")),
            "pycoati summary — demo\n\
             tests n/a, runtime n/a, coverage n/a, ran_pytest false, ran_coverage false\n\
             top suspicious tests (0):\n"
        );
    }

    #[test]
    fn a_full_run_renders_every_section() {
        let mut inv = inventory("/work/demo", "demo");
        inv.suite = Suite {
            test_count: Some(42),
            runtime_seconds: Some(3.417),
            line_coverage_pct: Some(87.5),
            slowest_tests: vec![slow("tests/x.py::test_slow", 3.214)],
            costly_functions: vec![
                costly("tests/x.py::test_grid", 64, 19.84, 0.97, true),
                costly("tests/x.py::test_slow", 1, 3.214, 0.0, false),
                costly("tests/x.py::test_quick", 1, 0.5, 0.0, false),
            ],
            marker_shares: vec![MarkerShare {
                marker: "database".to_string(),
                test_count: Some(885),
                seconds: Some(2.1),
                runtime_share: Some(0.62),
            }],
            measured_seconds: Some(30.0),
            fixture_seconds: Some(20.0),
            fixture_timings: None,
        };
        inv.tool = ToolInfo::with_runtime(true, true);
        inv.test_functions = vec![
            test_record("tests/x.py::test_two", 0.4),
            test_record("tests/x.py::test_one", 0.85),
        ];
        inv.top_suspicious.test_functions =
            vec!["tests/x.py::test_one".to_string(), "tests/x.py::test_two".to_string()];
        inv.accepted.stale = vec![StaleAcceptance {
            test: "tests/x.py::test_old".to_string(),
            signal: "zero_asserts".to_string(),
            reason: "smoke".to_string(),
            status: "unknown_test".to_string(),
            detail: "no such test".to_string(),
        }];

        assert_eq!(
            render(&inv),
            "pycoati summary — demo\n\
             tests 42, runtime 3.42s, coverage 87.50%, ran_pytest true, ran_coverage true\n\
             top suspicious tests (2):\n\
             \x20 0.85  tests/x.py::test_one\n\
             \x20 0.40  tests/x.py::test_two\n\
             slowest tests, 1.00s and over (1):\n\
             \x20 3.21s  tests/x.py::test_slow\n\
             costliest parametrized functions (1):\n\
             \x20 19.84s  64 cases  fixture 97%  tests/x.py::test_grid  fixture-dominated\n\
             costly functions: top 3 = 78.5% of measured test time; fixture setup+teardown 66.7% of it\n\
             marker database: 62.0% of measured test time, 885 tests\n\
             stale accept entries (1):\n\
             \x20 tests/x.py::test_old — zero_asserts [unknown_test]\n"
        );
    }

    #[test]
    fn single_case_functions_are_not_repeated_under_costly() {
        let mut inv = inventory("/work/demo", "demo");
        inv.suite.costly_functions = vec![
            costly("tests/x.py::test_slow", 1, 5.0, 0.0, false),
            costly("tests/x.py::test_small_grid", 3, 0.4, 0.95, true),
            costly("tests/x.py::test_cheap_grid", 3, 0.4, 0.0, false),
        ];
        let out = render(&inv);
        assert!(
            out.contains(
                "costliest parametrized functions (1):\n  0.40s  3 cases  fixture 95%  tests/x.py::test_small_grid  fixture-dominated\n"
            ),
            "got: {out}"
        );
        assert!(!out.contains("test_slow"), "a single case is under slowest tests: {out}");
        assert!(!out.contains("test_cheap_grid"), "under the floor and not flagged: {out}");
    }

    #[test]
    fn a_static_scan_lists_the_largest_grids() {
        let mut inv = inventory("/work/demo", "demo");
        let mut grid = test_record("tests/x.py::test_grid", 0.0);
        grid.static_case_count = Some(64);
        let mut unknown = test_record("tests/x.py::test_unknown", 0.0);
        unknown.static_case_count = None;
        inv.test_functions = vec![test_record("tests/x.py::test_plain", 0.0), unknown, grid];
        let out = render(&inv);
        assert!(
            out.ends_with(
                "largest parametrize grids, static count (1):\n  64 cases  tests/x.py::test_grid\n\
                 grid size unknown: 1 functions\n"
            ),
            "got: {out}"
        );
    }

    #[test]
    fn tests_under_the_floor_are_not_slow() {
        let mut inv = inventory("/work/demo", "demo");
        inv.suite.slowest_tests = vec![
            slow("tests/x.py::test_at_floor", SLOW_TEST_SECONDS),
            slow("tests/x.py::test_quick", 0.99),
        ];
        let out = render(&inv);
        assert!(out
            .contains("slowest tests, 1.00s and over (1):\n  1.00s  tests/x.py::test_at_floor\n"));
        assert!(!out.contains("test_quick"), "got: {out}");
    }

    #[test]
    fn a_suite_with_only_quick_tests_has_no_slow_section() {
        let mut inv = inventory("/work/demo", "demo");
        inv.suite.slowest_tests = vec![slow("tests/x.py::test_quick", 0.02)];
        assert!(!render(&inv).contains("slowest"), "the section is dropped, not left empty");
    }

    #[test]
    fn the_title_adds_the_project_name_when_it_differs_from_the_directory() {
        let out = render(&inventory("/work/checkout", "thunder_pkg"));
        assert!(out.starts_with("pycoati summary — checkout (thunder_pkg)\n"), "got: {out}");
    }

    #[test]
    fn a_workspace_gets_a_title_and_one_block_per_member() {
        let mut second = inventory("/ws/packages/pkg_b", "pkg-b");
        second.test_functions = vec![test_record("tests/b.py::test_b", 0.5)];
        second.top_suspicious.test_functions = vec!["tests/b.py::test_b".to_string()];
        let ws = WorkspaceInventory {
            schema_version: "3".to_string(),
            workspace_root: PathBuf::from("/ws"),
            members: vec![inventory("/ws/packages/pkg_a", "pkg_a"), second],
            tool: ToolInfo::with_runtime(false, false),
        };

        assert_eq!(
            render_workspace(&ws),
            "pycoati summary — ws (2 members)\n\
             \n\
             ## pkg_a\n\
             tests n/a, runtime n/a, coverage n/a, ran_pytest false, ran_coverage false\n\
             top suspicious tests (0):\n\
             \n\
             ## pkg_b (pkg-b)\n\
             tests n/a, runtime n/a, coverage n/a, ran_pytest false, ran_coverage false\n\
             top suspicious tests (1):\n\
             \x20 0.50  tests/b.py::test_b\n"
        );
    }
}
