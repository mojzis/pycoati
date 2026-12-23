//! Pretty-print an [`crate::Inventory`] to plain text for terminal use.
//!
//! Pure function: no I/O, no color, no tracing. The renderer reads the
//! already-populated inventory and emits aligned-column sections separated by
//! `-`-underlines (section headers) and a `=`-underline (document title). No
//! pipe characters, no markdown — terminal-friendly output users can pipe
//! into `less` or grep.
//!
//! Output shape (locked in Run 3 spec, step 11; Phase 2 adds `stubs`;
//! Run 4 phase 3 updates the title to surface the directory basename and
//! disambiguate against the pyproject `[project].name` only when they
//! differ):
//!
//! ```text
//! pycoati audit — <basename>                       # when basename == project.name
//! pycoati audit — <basename> (<project name>)      # when they differ
//! ============================
//!
//! Suite
//! -----
//!   tests           <count or —>
//!   runtime         <seconds or —>s
//!   coverage        <pct or —>%
//!   marker <name>: <pct>% of measured test time, <n> tests   # one per --cost-marker
//!
//! Top suspicious tests
//! --------------------
//!   score  nodeid                                    asserts  mocks  stubs  smells
//!    …
//!
//! Top costly functions (measured time over all cases)
//! ---------------------------------------------------
//!   total  cases  setup  call  teardown  fixture  nodeid
//!    …                                     # `fixture-dominated` marks a flagged row
//!   (<n> more not shown, under 0.05s each)  # omitted when none
//!   top <n> = <pct>% of measured test time; fixture setup+teardown <pct>% of it
//!
//! Without measured durations (`--static-only`, or pytest failed) the
//! section ranks by `static_case_count` instead, headed
//! `Top costly functions (static case count, not time)`, followed by a
//! `grid size unknown (<n>)` list of the counts that could not be read.
//!
//! Top costly fixtures (setup time, teardown not included)  # only with --fixture-timing
//! -------------------------------------------------------
//!   total  setups  tests  scope  fixture  defined at
//!    …
//!   (<n> more not shown)                  # omitted when none
//!
//! In the per-test `asserts` column, `2+1x` means two syntactic assertions
//! plus one external-verification call site (a checked child process — see
//! [`crate::verification`]), and `0+2h` means two assertion-helper calls
//! (`helper_assertion_count`). A plain number means neither.
//!
//! Accepted findings (held back from the shortlist)   # omitted when empty
//! -----------------------------------------------
//!   <nodeid> — <signal>
//!       <reason>
//!
//! Stale acceptances (actionable again)               # omitted when empty
//! -----------------------------------
//!   <nodeid> — <signal> [<status>]
//!       <detail>
//!
//! Top suspicious files
//! --------------------
//!   score  path                  tests  asserts  mocks  stubs  smells
//!    …
//!
//! SUT calls (top 20)
//! ------------------
//!   count  name
//!    …
//! ```

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::{FileRecord, Inventory, Project, TestRecord, WorkspaceInventory};

/// Render a [`WorkspaceInventory`] as plain text: a workspace-level
/// header naming the basename + member count, followed by one section
/// per member. Each member section is rendered via the existing
/// [`render`] helper so the per-member output is unchanged.
pub fn render_workspace(ws: &WorkspaceInventory, top_n: usize) -> String {
    let mut out = String::new();
    let basename = ws.workspace_root.file_name().and_then(|n| n.to_str()).unwrap_or("workspace");
    let header = format!("pycoati workspace audit — {basename} ({} members)", ws.members.len());
    out.push_str(&header);
    out.push('\n');
    for _ in 0..header.chars().count() {
        out.push('=');
    }
    out.push('\n');
    for inv in &ws.members {
        out.push('\n');
        let member_name =
            inv.project.path.file_name().and_then(|n| n.to_str()).unwrap_or(&inv.project.name);
        let section = format!("Member: {member_name}");
        out.push_str(&section);
        out.push('\n');
        for _ in 0..section.chars().count() {
            out.push('-');
        }
        out.push('\n');
        out.push_str(&render(inv, top_n));
    }
    out
}

/// Render the inventory as plain text using `top_n` for both the test and
/// file suspicious sections. Returns the formatted string; the caller writes
/// it to stdout or a file.
pub fn render(inv: &Inventory, top_n: usize) -> String {
    let mut out = String::new();
    render_title(&mut out, &inv.project);
    out.push('\n');
    render_suite(&mut out, inv);
    out.push('\n');
    render_top_tests(&mut out, inv, top_n);
    out.push('\n');
    render_costly(&mut out, inv, top_n);
    out.push('\n');
    render_fixtures(&mut out, inv, top_n);
    render_accepted(&mut out, inv);
    render_top_files(&mut out, inv, top_n);
    out.push('\n');
    render_sut_calls(&mut out, inv);
    out
}

fn render_title(out: &mut String, project: &Project) {
    // Prefer the directory basename as the primary identifier — that's what
    // users typed on the command line and recognise — and surface the
    // pyproject `[project].name` as a secondary token only when it differs
    // (the two routinely disagree: `zazzy-thunder` checkout, `thunder_pkg`
    // package). When `project.path` has no `file_name()` (e.g. it's the
    // filesystem root), fall back to the project name as the primary.
    let title = format!("pycoati audit — {}", project.display_name());
    // The em-dash is a single Unicode char counted via `chars().count()` so
    // multi-byte chars do not over-extend the underline.
    let underline_len = title.chars().count();
    out.push_str(&title);
    out.push('\n');
    for _ in 0..underline_len {
        out.push('=');
    }
    out.push('\n');
}

fn render_section_header(out: &mut String, header: &str) {
    out.push_str(header);
    out.push('\n');
    for _ in 0..header.chars().count() {
        out.push('-');
    }
    out.push('\n');
}

fn render_suite(out: &mut String, inv: &Inventory) {
    render_section_header(out, "Suite");
    let tests = inv.suite.test_count.map_or_else(|| "—".to_string(), |n| n.to_string());
    let runtime =
        inv.suite.runtime_seconds.map_or_else(|| "—s".to_string(), |s| format!("{s:.2}s"));
    let coverage =
        inv.suite.line_coverage_pct.map_or_else(|| "—%".to_string(), |c| format!("{c:.2}%"));
    let _ = writeln!(out, "  tests           {tests}");
    let _ = writeln!(out, "  runtime         {runtime}");
    let _ = writeln!(out, "  coverage        {coverage}");
    for share in &inv.suite.marker_shares {
        let _ =
            writeln!(out, "  marker {}: {}", share.marker, crate::cost::marker_share_text(share));
    }
}

/// Render "Top costly functions": measured time summed over each
/// function's cases when durations ran, else the static case count.
///
/// Rows under [`crate::cost::COSTLY_ROW_MIN_SECONDS`] are left out and
/// counted in a closing line: at pytest's 10 ms resolution their order is
/// rounding. Every stage is in seconds, so a row adds up:
/// `total = setup + call + teardown`.
fn render_costly(out: &mut String, inv: &Inventory, top_n: usize) {
    if inv.suite.costly_functions.is_empty() {
        render_static_costly(out, inv, top_n);
        return;
    }
    render_section_header(out, "Top costly functions (measured time over all cases)");
    let (mut shown, mut hidden) = crate::cost::shown_costly(&inv.suite.costly_functions);
    hidden += shown.len().saturating_sub(top_n);
    shown.truncate(top_n);
    if shown.is_empty() {
        out.push_str("  (none)\n");
    } else {
        let rows: Vec<[String; 7]> = shown
            .iter()
            .map(|f| {
                let nodeid = if f.fixture_dominated {
                    format!("{}  [fixture-dominated]", f.nodeid)
                } else {
                    f.nodeid.clone()
                };
                [
                    format!("{:.2}s", f.total_seconds),
                    f.case_count.to_string(),
                    format!("{:.2}s", f.setup_seconds),
                    format!("{:.2}s", f.call_seconds),
                    format!("{:.2}s", f.teardown_seconds),
                    format!("{:.0}%", f.fixture_share * 100.0),
                    nodeid,
                ]
            })
            .collect();
        write_right_aligned_table(
            out,
            ["total", "cases", "setup", "call", "teardown", "fixture", "nodeid"],
            &rows,
        );
    }
    if hidden > 0 {
        let _ = writeln!(
            out,
            "  ({hidden} more not shown, under {:.2}s each)",
            crate::cost::COSTLY_ROW_MIN_SECONDS
        );
    }
    if let Some(text) = crate::cost::coverage_text(&shown, &inv.suite) {
        let _ = writeln!(out, "  {text}");
    }
}

/// Render "Top costly fixtures". Nothing at all when fixtures were not
/// timed.
fn render_fixtures(out: &mut String, inv: &Inventory, top_n: usize) {
    let Some(timings) = &inv.suite.fixture_timings else { return };
    render_section_header(out, "Top costly fixtures (setup time, teardown not included)");
    let shown = &timings[..timings.len().min(top_n)];
    if shown.is_empty() {
        out.push_str("  (none)\n");
    } else {
        let rows: Vec<[String; 6]> = shown
            .iter()
            .map(|f| {
                [
                    format!("{:.2}s", f.total_seconds),
                    f.setup_count.to_string(),
                    f.test_count.to_string(),
                    f.scope.clone(),
                    f.name.clone(),
                    f.defined_at.clone(),
                ]
            })
            .collect();
        write_right_aligned_table(
            out,
            ["total", "setups", "tests", "scope", "fixture", "defined at"],
            &rows,
        );
    }
    let hidden = timings.len() - shown.len();
    if hidden > 0 {
        let _ = writeln!(out, "  ({hidden} more not shown)");
    }
    out.push('\n');
}

fn render_static_costly(out: &mut String, inv: &Inventory, top_n: usize) {
    render_section_header(out, "Top costly functions (static case count, not time)");
    let grids = crate::cost::static_grids(&inv.test_functions);
    if grids.counted.is_empty() && grids.unknown.is_empty() {
        out.push_str("  (none)\n");
        return;
    }
    if !grids.counted.is_empty() {
        let rows: Vec<[String; 2]> = grids
            .counted
            .iter()
            .take(top_n)
            .map(|(n, t)| [n.to_string(), t.nodeid.clone()])
            .collect();
        write_right_aligned_table(out, ["cases", "nodeid"], &rows);
    }
    if !grids.unknown.is_empty() {
        let _ = writeln!(
            out,
            "  grid size unknown ({}): cases not countable from the source",
            grids.unknown.len()
        );
        for t in grids.unknown.iter().take(top_n) {
            let _ = writeln!(out, "    {}", t.nodeid);
        }
    }
}

/// A table whose columns are right-aligned except the last, which is
/// left as is (a nodeid).
fn write_right_aligned_table<const N: usize>(
    out: &mut String,
    headers: [&str; N],
    rows: &[[String; N]],
) {
    let mut widths = headers.map(|h| h.chars().count());
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut line = |cells: [&str; N]| {
        for (i, (cell, width)) in cells.iter().zip(widths).enumerate() {
            if i + 1 == N {
                let _ = write!(out, "  {cell}");
            } else {
                let _ = write!(out, "  {cell:>width$}");
            }
        }
        out.push('\n');
    };
    line(headers);
    for row in rows {
        line(row.each_ref().map(String::as_str));
    }
}

/// One row in the "Top suspicious tests" table — pre-rendered string cells
/// kept together so column widths can be computed across the full row set
/// in a single pass.
struct TestRow {
    score: String,
    nodeid: String,
    asserts: String,
    mocks: String,
    stubs: String,
    smells: String,
}

fn render_top_tests(out: &mut String, inv: &Inventory, top_n: usize) {
    render_section_header(out, "Top suspicious tests");
    if inv.top_suspicious.test_functions.is_empty() {
        out.push_str("  (none)\n");
        return;
    }

    let rows: Vec<TestRow> =
        inv.shortlisted_tests().take(top_n).map(|t| build_test_row(&t.nodeid, t)).collect();

    if rows.is_empty() {
        out.push_str("  (none)\n");
        return;
    }

    let headers = ["score", "nodeid", "asserts", "mocks", "stubs", "smells"];
    let mut widths = [0_usize; 6];
    for (i, h) in headers.iter().enumerate() {
        widths[i] = h.len();
    }
    for r in &rows {
        widths[0] = widths[0].max(r.score.chars().count());
        widths[1] = widths[1].max(r.nodeid.chars().count());
        widths[2] = widths[2].max(r.asserts.chars().count());
        widths[3] = widths[3].max(r.mocks.chars().count());
        widths[4] = widths[4].max(r.stubs.chars().count());
        widths[5] = widths[5].max(r.smells.chars().count());
    }

    // Header line: score / asserts / mocks / stubs right-aligned (numeric),
    // nodeid and smells left-aligned.
    let _ = writeln!(
        out,
        "  {sc:>w0$}  {nd:<w1$}  {as_:>w2$}  {mk:>w3$}  {st:>w4$}  {sm}",
        sc = headers[0],
        nd = headers[1],
        as_ = headers[2],
        mk = headers[3],
        st = headers[4],
        sm = headers[5],
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3],
        w4 = widths[4],
    );
    for r in &rows {
        let _ = writeln!(
            out,
            "  {sc:>w0$}  {nd:<w1$}  {as_:>w2$}  {mk:>w3$}  {st:>w4$}  {sm}",
            sc = r.score,
            nd = r.nodeid,
            as_ = r.asserts,
            mk = r.mocks,
            st = r.stubs,
            sm = r.smells,
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
            w4 = widths[4],
        );
    }
}

fn build_test_row(nodeid: &str, t: &TestRecord) -> TestRow {
    let smells = join_smell_categories(&t.smell_hits);
    TestRow {
        score: format!("{:.2}", t.suspicion_score),
        nodeid: nodeid.to_string(),
        asserts: asserts_cell(t),
        // The per-test `mock_overuse` numerator minus `stubs_count`, which
        // renders in its own column.
        mocks: t.mock_construction_count.saturating_add(t.patch_decorator_count).to_string(),
        stubs: t.stubs_count.to_string(),
        smells,
    }
}

/// The asserts cell for one test row: `assertion_count`, followed by
/// `+<n>h` for assertion-helper calls and `+<n>x` for child-process checks.
/// Both verify without an assertion site in the body, so a bare `0` would
/// read as "verifies nothing"; the JSON carries the exact counts in
/// `helper_assertion_count` and `external_verification_count`.
fn asserts_cell(t: &TestRecord) -> String {
    let helpers = match t.helper_assertion_count {
        0 => String::new(),
        n => format!("+{n}h"),
    };
    let external = match t.external_verification_count {
        0 => String::new(),
        n => format!("+{n}x"),
    };
    format!("{}{helpers}{external}", t.assertion_count)
}

fn join_smell_categories(hits: &[crate::SmellHit]) -> String {
    if hits.is_empty() {
        return "—".to_string();
    }
    let mut cats: Vec<&str> = hits.iter().map(|h| h.category.as_str()).collect();
    cats.sort_unstable();
    cats.dedup();
    cats.join(", ")
}

/// Render the accepted-findings sections, or nothing at all.
///
/// Skipped entirely when no baseline matched anything — a project without
/// acceptances should not grow two empty headers. Reasons are printed in
/// full on their own line: the reason is the whole point of the entry, and
/// truncating it to fit a column would hide the judgement being recorded.
fn render_accepted(out: &mut String, inv: &Inventory) {
    let accepted = &inv.accepted;
    if accepted.findings.is_empty() && accepted.stale.is_empty() {
        return;
    }

    if !accepted.findings.is_empty() {
        let scope = if accepted.included_in_shortlist {
            "Accepted findings (kept in the shortlist)"
        } else {
            "Accepted findings (held back from the shortlist)"
        };
        render_section_header(out, scope);
        for f in &accepted.findings {
            let _ = writeln!(out, "  {} — {}", f.test, f.signal);
            let _ = writeln!(out, "      {}", f.reason);
        }
        out.push('\n');
    }

    if !accepted.stale.is_empty() {
        render_section_header(out, "Stale acceptances (actionable again)");
        for s in &accepted.stale {
            let _ = writeln!(out, "  {} — {} [{}]", s.test, s.signal, s.status);
            let _ = writeln!(out, "      {}", s.detail);
        }
        out.push('\n');
    }
}

struct FileRow {
    score: String,
    path: String,
    tests: String,
    asserts: String,
    mocks: String,
    stubs: String,
    smells: String,
}

fn render_top_files(out: &mut String, inv: &Inventory, top_n: usize) {
    render_section_header(out, "Top suspicious files");
    if inv.top_suspicious.files.is_empty() {
        out.push_str("  (none)\n");
        return;
    }

    let by_path: BTreeMap<String, &FileRecord> =
        inv.files.iter().map(|f| (f.path.display().to_string(), f)).collect();

    // File scores live on `top_suspicious.files` as ordered paths; we don't
    // get the score back. Recompute display score by averaging that file's
    // tests (mirroring the JSON pipeline's ordering).
    let test_scores_by_file = group_test_scores_by_file(inv);

    let rows: Vec<FileRow> = inv
        .top_suspicious
        .files
        .iter()
        .take(top_n)
        .filter_map(|path| {
            by_path.get(path.as_str()).map(|f| {
                build_file_row(path, f, test_scores_by_file.get(path.as_str()).map(Vec::as_slice))
            })
        })
        .collect();

    if rows.is_empty() {
        out.push_str("  (none)\n");
        return;
    }

    let headers = ["score", "path", "tests", "asserts", "mocks", "stubs", "smells"];
    let mut widths = [0_usize; 7];
    for (i, h) in headers.iter().enumerate() {
        widths[i] = h.len();
    }
    for r in &rows {
        widths[0] = widths[0].max(r.score.chars().count());
        widths[1] = widths[1].max(r.path.chars().count());
        widths[2] = widths[2].max(r.tests.chars().count());
        widths[3] = widths[3].max(r.asserts.chars().count());
        widths[4] = widths[4].max(r.mocks.chars().count());
        widths[5] = widths[5].max(r.stubs.chars().count());
        widths[6] = widths[6].max(r.smells.chars().count());
    }

    let _ = writeln!(
        out,
        "  {sc:>w0$}  {pt:<w1$}  {ts:>w2$}  {as_:>w3$}  {mk:>w4$}  {st:>w5$}  {sm}",
        sc = headers[0],
        pt = headers[1],
        ts = headers[2],
        as_ = headers[3],
        mk = headers[4],
        st = headers[5],
        sm = headers[6],
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3],
        w4 = widths[4],
        w5 = widths[5],
    );
    for r in &rows {
        let _ = writeln!(
            out,
            "  {sc:>w0$}  {pt:<w1$}  {ts:>w2$}  {as_:>w3$}  {mk:>w4$}  {st:>w5$}  {sm}",
            sc = r.score,
            pt = r.path,
            ts = r.tests,
            as_ = r.asserts,
            mk = r.mocks,
            st = r.stubs,
            sm = r.smells,
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
            w4 = widths[4],
            w5 = widths[5],
        );
    }
}

fn build_file_row(path: &str, f: &FileRecord, scores: Option<&[f64]>) -> FileRow {
    // Delegate to `suspicion::score_file` — single source of truth for the
    // file-score formula. Without per-test scores the pretty output shows
    // 0.00 (no scores means nothing to average).
    let score = scores.map_or(0.0, |s| crate::suspicion::score_file(f, s));
    FileRow {
        score: format!("{score:.2}"),
        path: path.to_string(),
        tests: f.test_function_count.to_string(),
        asserts: f.assertion_count.to_string(),
        mocks: (f.mock_construction_count + f.patch_decorator_count).to_string(),
        stubs: f.stubs_count.to_string(),
        smells: f.smell_hits.len().to_string(),
    }
}

fn group_test_scores_by_file(inv: &Inventory) -> BTreeMap<String, Vec<f64>> {
    let mut grouped: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for t in &inv.test_functions {
        grouped.entry(t.file.display().to_string()).or_default().push(t.suspicion_score);
    }
    grouped
}

fn render_sut_calls(out: &mut String, inv: &Inventory) {
    render_section_header(out, "SUT calls (top 20)");
    if inv.sut_calls.top_called.is_empty() {
        out.push_str("  (none)\n");
        return;
    }

    let by_name: BTreeMap<&str, u64> =
        inv.sut_calls.by_name.iter().map(|e| (e.name.as_str(), e.test_function_count)).collect();

    let rows: Vec<(String, String)> = inv
        .sut_calls
        .top_called
        .iter()
        .map(|name| {
            let count = by_name.get(name.as_str()).copied().unwrap_or(0);
            (count.to_string(), name.clone())
        })
        .collect();

    let mut count_w = "count".len();
    for (c, _) in &rows {
        count_w = count_w.max(c.chars().count());
    }

    let header_count = "count";
    let _ = writeln!(out, "  {header_count:>count_w$}  name");
    for (c, n) in &rows {
        let _ = writeln!(out, "  {c:>count_w$}  {n}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Inventory, Project, SmellHit, Suite, SutCallEntry, SutCalls, TestRecord, ToolInfo,
        TopSuspicious,
    };
    use std::path::PathBuf;

    fn empty_inv() -> Inventory {
        Inventory {
            schema_version: "3".to_string(),
            // Pick a path whose basename matches the project name so the
            // title-rendering helper produces the single-token form
            // `pycoati audit — demo`. Tests that exercise the
            // basename-differs branch construct their own `Project`.
            project: Project { path: PathBuf::from("/demo"), name: "demo".to_string() },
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
            accepted: crate::Accepted::none(false),
            tool: ToolInfo::with_runtime(false, false),
        }
    }

    fn make_test(nodeid: &str, score: f64, asserts: u64, patches: u64) -> TestRecord {
        TestRecord {
            nodeid: nodeid.to_string(),
            file: PathBuf::from("tests/x.py"),
            line: 1,
            assertion_count: asserts,
            only_asserts_on_mock: false,
            mock_assertion_count: 0,
            patch_decorator_count: patches,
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

    fn accepted_with(included: bool) -> crate::Accepted {
        crate::Accepted {
            path: Some(PathBuf::from(".pycoati-accept.toml")),
            included_in_shortlist: included,
            findings: vec![crate::AcceptedFinding {
                test: "tests/x.py::test_smoke".to_string(),
                signal: "zero_asserts".to_string(),
                reason: "assertions run in a child interpreter".to_string(),
                reviewed: None,
                fingerprint: None,
            }],
            stale: vec![crate::StaleAcceptance {
                test: "tests/x.py::test_gone".to_string(),
                signal: "mock_overuse".to_string(),
                reason: "boundary stubs only".to_string(),
                status: "unknown_test".to_string(),
                detail: "no test function with this nodeid in the current inventory".to_string(),
            }],
        }
    }

    #[test]
    fn accepted_sections_name_the_finding_the_signal_and_the_reason() {
        let mut inv = empty_inv();
        inv.accepted = accepted_with(false);
        let out = render(&inv, 20);

        assert!(out.contains("Accepted findings (held back from the shortlist)"), "{out}");
        assert!(out.contains("tests/x.py::test_smoke — zero_asserts"), "{out}");
        assert!(out.contains("      assertions run in a child interpreter"), "{out}");
        assert!(out.contains("Stale acceptances (actionable again)"), "{out}");
        assert!(out.contains("tests/x.py::test_gone — mock_overuse [unknown_test]"), "{out}");
    }

    #[test]
    fn accepted_header_says_so_when_the_shortlist_was_not_filtered() {
        let mut inv = empty_inv();
        inv.accepted = accepted_with(true);
        let out = render(&inv, 20);

        assert!(out.contains("Accepted findings (kept in the shortlist)"), "{out}");
        assert!(!out.contains("held back"), "{out}");
    }

    #[test]
    fn accepted_sections_are_absent_when_nothing_was_accepted() {
        let out = render(&empty_inv(), 20);
        assert!(!out.contains("Accepted findings"), "{out}");
        assert!(!out.contains("Stale acceptances"), "{out}");
    }

    #[test]
    fn asserts_column_marks_external_verification() {
        let mut inv = empty_inv();
        let mut verified = make_test("tests/probe.py::test_wheel", 0.02, 0, 0);
        verified.external_verification_count = 1;
        let plain = make_test("tests/probe.py::test_empty", 0.22, 0, 0);
        inv.top_suspicious.test_functions = vec![verified.nodeid.clone(), plain.nodeid.clone()];
        inv.test_functions = vec![verified, plain];
        let out = render(&inv, 20);
        let verified_row =
            out.lines().find(|l| l.contains("test_wheel")).expect("verified row rendered");
        assert!(
            verified_row.contains("0+1x"),
            "a checked child process must not render as a bare 0: {verified_row}"
        );
        let plain_row = out.lines().find(|l| l.contains("test_empty")).expect("plain row rendered");
        assert!(!plain_row.contains('x'), "an unverified test keeps a bare count: {plain_row}");
    }

    #[test]
    fn mocks_column_matches_the_mock_overuse_numerator() {
        // `stubs_count` has its own column; `mocks` is the rest of the
        // per-test `mock_overuse` sum.
        let mut inv = empty_inv();
        let mut t = make_test("tests/probe.py::test_mocky", 0.3, 1, 1);
        t.mock_construction_count = 3;
        inv.top_suspicious.test_functions = vec![t.nodeid.clone()];
        inv.test_functions = vec![t];
        let out = render(&inv, 20);
        let row = out.lines().find(|l| l.contains("test_mocky")).expect("row rendered");
        assert!(
            row.split_whitespace().any(|cell| cell == "4"),
            "3 constructions + 1 decorator: {row}"
        );
    }

    #[test]
    fn asserts_column_marks_helper_verification() {
        let mut inv = empty_inv();
        let mut helped = make_test("tests/probe.py::test_frame", 0.02, 0, 0);
        helped.helper_assertion_count = 2;
        helped.external_verification_count = 1;
        inv.top_suspicious.test_functions = vec![helped.nodeid.clone()];
        inv.test_functions = vec![helped];
        let out = render(&inv, 20);
        let row = out.lines().find(|l| l.contains("test_frame")).expect("row rendered");
        assert!(row.contains("0+2h+1x"), "helper calls must not render as a bare 0: {row}");
    }

    #[test]
    fn render_handles_empty_inventory() {
        let inv = empty_inv();
        let out = render(&inv, 20);
        let lines: Vec<&str> = out.lines().collect();
        // Title line + matching `=` underline. `chars().count()` matters
        // because the title contains the em-dash, which is multi-byte.
        let title = "pycoati audit — demo";
        assert_eq!(lines[0], title);
        let underline = lines[1];
        assert_eq!(underline.chars().count(), title.chars().count());
        assert!(underline.chars().all(|c| c == '='), "underline not all '=': {underline:?}");
        // All four section headers must render even when their content is empty.
        for header in
            ["Suite", "Top suspicious tests", "Top suspicious files", "SUT calls (top 20)"]
        {
            assert!(out.contains(header), "missing section header '{header}' in:\n{out}");
        }
    }

    fn costly(
        nodeid: &str,
        cases: u64,
        setup: f64,
        call: f64,
        teardown: f64,
    ) -> crate::CostlyFunction {
        let total = setup + call + teardown;
        crate::CostlyFunction {
            nodeid: nodeid.to_string(),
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
    fn costly_section_ranks_measured_functions_and_marks_fixture_dominated() {
        let mut inv = empty_inv();
        let mut grid = costly("tests/x.py::test_grid", 64, 19.2, 0.64, 0.0);
        grid.fixture_dominated = true;
        inv.suite.costly_functions = vec![
            grid,
            costly("tests/x.py::test_slow", 1, 0.0, 3.0, 0.0),
            costly("tests/x.py::test_teardown", 6, 0.3, 0.32, 1.32),
            costly("tests/x.py::test_tick", 1, 0.01, 0.0, 0.0),
            costly("tests/x.py::test_tock", 1, 0.0, 0.01, 0.0),
        ];
        inv.suite.measured_seconds = Some(40.0);
        inv.suite.fixture_seconds = Some(22.0);
        let out = render(&inv, 20);
        // Every stage in seconds, so a row adds up; ticks at pytest's
        // resolution are counted, not ranked.
        let section = "Top costly functions (measured time over all cases)\n\
                       ---------------------------------------------------\n\
                       \x20  total  cases   setup   call  teardown  fixture  nodeid\n\
                       \x20 19.84s     64  19.20s  0.64s     0.00s      97%  tests/x.py::test_grid  [fixture-dominated]\n\
                       \x20  3.00s      1   0.00s  3.00s     0.00s       0%  tests/x.py::test_slow\n\
                       \x20  1.94s      6   0.30s  0.32s     1.32s      84%  tests/x.py::test_teardown\n\
                       \x20 (2 more not shown, under 0.05s each)\n\
                       \x20 top 3 = 62.0% of measured test time; fixture setup+teardown 55.0% of it\n";
        assert!(out.contains(section), "got:\n{out}");
        // Sits right after the suspicious tests.
        let suspicious = out.find("Top suspicious tests").expect("suspicious section");
        let costly = out.find("Top costly functions").expect("costly section");
        let files = out.find("Top suspicious files").expect("files section");
        assert!(suspicious < costly && costly < files);
    }

    #[test]
    fn fixture_section_lists_the_top_and_counts_the_rest() {
        let mut inv = empty_inv();
        assert!(!render(&inv, 20).contains("Top costly fixtures"), "absent when not timed");

        let timing = |name: &str, scope: &str, setups, seconds, tests| crate::FixtureTiming {
            name: name.to_string(),
            scope: scope.to_string(),
            defined_at: "tests/conftest.py:7".to_string(),
            setup_count: setups,
            total_seconds: seconds,
            test_count: tests,
        };
        inv.suite.fixture_timings = Some(vec![
            timing("seeded_db", "function", 64, 0.65, 64),
            timing("server", "session", 1, 0.05, 3),
            timing("settings", "function", 2, 0.0, 2),
        ]);
        let section = "Top costly fixtures (setup time, teardown not included)\n\
                       -------------------------------------------------------\n\
                       \x20 total  setups  tests     scope    fixture  defined at\n\
                       \x20 0.65s      64     64  function  seeded_db  tests/conftest.py:7\n\
                       \x20 0.05s       1      3   session     server  tests/conftest.py:7\n\
                       \x20 (1 more not shown)\n\nTop suspicious files\n";
        let out = render(&inv, 2);
        assert!(out.contains(section), "got:\n{out}");

        inv.suite.fixture_timings = Some(Vec::new());
        assert!(render(&inv, 20).contains("teardown not included)\n-------------------------------------------------------\n  (none)\n"));
    }

    #[test]
    fn static_costly_section_lists_unknown_grids_apart() {
        let mut inv = empty_inv();
        let mut grid = make_test("tests/x.py::test_grid", 0.0, 1, 0);
        grid.static_case_count = Some(64);
        let mut small = make_test("tests/x.py::test_small", 0.0, 1, 0);
        small.static_case_count = Some(3);
        let mut unknown = make_test("tests/x.py::test_unknown", 0.0, 1, 0);
        unknown.static_case_count = None;
        let plain = make_test("tests/x.py::test_plain", 0.0, 1, 0);
        inv.test_functions = vec![unknown, small, plain, grid];
        let out = render(&inv, 20);
        let section = "Top costly functions (static case count, not time)\n\
                       --------------------------------------------------\n\
                       \x20 cases  nodeid\n\
                       \x20    64  tests/x.py::test_grid\n\
                       \x20     3  tests/x.py::test_small\n\
                       \x20 grid size unknown (1): cases not countable from the source\n\
                       \x20   tests/x.py::test_unknown\n";
        assert!(out.contains(section), "got:\n{out}");
        assert!(!out.contains("test_plain"), "a single-case function is not a grid");
    }

    #[test]
    fn marker_shares_render_in_the_suite_block() {
        let mut inv = empty_inv();
        let share = |marker: &str, count, runtime| crate::MarkerShare {
            marker: marker.to_string(),
            test_count: count,
            seconds: None,
            runtime_share: runtime,
        };
        inv.suite.marker_shares = vec![
            share("database", Some(885), Some(0.6234)),
            share("a_rather_long_marker_name", Some(0), Some(0.0)),
            share("slow", None, None),
        ];
        let out = render(&inv, 20);
        assert!(
            out.contains("  marker database: 62.3% of measured test time, 885 tests\n"),
            "got:\n{out}"
        );
        assert!(
            out.contains("  marker a_rather_long_marker_name: no tests carry this marker\n"),
            "got:\n{out}"
        );
        assert!(
            out.contains("  marker slow: not measured (the pytest -m collection failed)\n"),
            "got:\n{out}"
        );
    }

    #[test]
    fn render_handles_static_only() {
        let inv = empty_inv();
        let out = render(&inv, 20);
        // Suite block uses `—` for None.
        assert!(out.contains("  tests           —"));
        assert!(out.contains("  runtime         —s"));
        assert!(out.contains("  coverage        —%"));
    }

    #[test]
    fn render_handles_empty_top_suspicious() {
        let inv = empty_inv();
        let out = render(&inv, 20);
        // Every empty section under its underline shows `(none)`.
        assert!(out.contains("Top suspicious tests\n--------------------\n  (none)"));
        assert!(out.contains("Top suspicious files\n--------------------\n  (none)"));
        assert!(out.contains("SUT calls (top 20)\n------------------\n  (none)"));
    }

    #[test]
    fn render_aligns_columns() {
        let mut inv = empty_inv();
        let t1 = make_test("tests/a.py::test_one", 0.5, 2, 4);
        let t2 = make_test("tests/longer/path/b.py::test_two_with_long_name", 0.4, 10, 1);
        inv.top_suspicious.test_functions = vec![t1.nodeid.clone(), t2.nodeid.clone()];
        inv.test_functions = vec![t1, t2];
        let out = render(&inv, 20);

        // Find the header line ("score  nodeid …") and the two data rows;
        // assert the score column starts at the same character offset on
        // each rendered row.
        let lines: Vec<&str> = out.lines().collect();
        let header_idx = lines.iter().position(|l| l.contains("score") && l.contains("nodeid"));
        let header_idx = header_idx.expect("found tests header");
        // `score` is right-aligned and `nodeid` left-aligned, so the column
        // that we can easily align-check is `nodeid`: same start offset on
        // both rows.
        let nodeid_col = lines[header_idx].find("nodeid").expect("header has 'nodeid'");
        for row in &lines[header_idx + 1..header_idx + 3] {
            assert!(row.len() > nodeid_col, "row too short: {row:?}");
            // Character at the nodeid column should NOT be space (the row's
            // nodeid begins there).
            let ch = row.chars().nth(nodeid_col);
            assert!(
                ch.is_some_and(|c| c != ' '),
                "row's nodeid column ({nodeid_col}) is not aligned: {row:?}"
            );
        }
    }

    #[test]
    fn render_score_format_two_decimals() {
        let mut inv = empty_inv();
        let t = make_test("tests/a.py::test_x", 0.123_456, 1, 0);
        inv.top_suspicious.test_functions = vec![t.nodeid.clone()];
        inv.test_functions = vec![t];
        let out = render(&inv, 20);
        assert!(out.contains(" 0.12 "), "expected score formatted as '0.12', got:\n{out}");
        assert!(!out.contains("0.123"), "two-decimal cap violated, got:\n{out}");
    }

    #[test]
    fn render_smell_categories_joined() {
        let mut inv = empty_inv();
        let mut t = make_test("tests/a.py::test_x", 0.5, 1, 0);
        let nodeid = t.nodeid.clone();
        t.smell_hits = vec![
            SmellHit {
                category: "mock_overuse".to_string(),
                test: Some(nodeid.clone()),
                line: 1,
                evidence: String::new(),
            },
            SmellHit {
                category: "mock_only_assertions".to_string(),
                test: Some(nodeid.clone()),
                line: 1,
                evidence: String::new(),
            },
        ];
        inv.top_suspicious.test_functions = vec![nodeid];
        inv.test_functions = vec![t];
        let out = render(&inv, 20);
        // Sorted form: "mock_only_assertions, mock_overuse".
        assert!(
            out.contains("mock_only_assertions, mock_overuse"),
            "expected sorted joined smells, got:\n{out}"
        );
    }

    #[test]
    fn render_no_markdown_syntax() {
        let mut inv = empty_inv();
        let t = make_test("tests/a.py::test_x", 0.5, 1, 0);
        let nodeid = t.nodeid.clone();
        inv.sut_calls.top_called = vec!["myproj.foo".to_string()];
        inv.sut_calls.by_name = vec![SutCallEntry {
            name: "myproj.foo".to_string(),
            test_function_count: 1,
            test_nodeids: vec![nodeid.clone()],
        }];
        inv.top_suspicious.test_functions = vec![nodeid];
        inv.test_functions = vec![t];
        let out = render(&inv, 20);
        assert!(!out.contains('|'), "pipe characters disallowed, got:\n{out}");
        assert!(!out.contains("---|"), "markdown table separators disallowed, got:\n{out}");
    }

    #[test]
    fn render_includes_stubs_column_in_test_table() {
        let mut inv = empty_inv();
        let mut t = make_test("tests/a.py::test_x", 0.5, 1, 0);
        t.stubs_count = 4;
        inv.top_suspicious.test_functions = vec![t.nodeid.clone()];
        inv.test_functions = vec![t];
        let out = render(&inv, 20);

        // Header line contains a `stubs` column between `mocks` and `smells`.
        let lines: Vec<&str> = out.lines().collect();
        let header = lines
            .iter()
            .find(|l| l.contains("score") && l.contains("nodeid") && l.contains("stubs"))
            .expect("tests header with stubs column");
        let mocks_at = header.find("mocks").expect("mocks header present");
        let stubs_at = header.find("stubs").expect("stubs header present");
        let smells_at = header.find("smells").expect("smells header present");
        assert!(
            mocks_at < stubs_at && stubs_at < smells_at,
            "expected column order mocks < stubs < smells, got header: {header:?}"
        );

        // The data row carries `4` in the stubs column.
        let row =
            lines.iter().find(|l| l.contains("::test_x")).expect("data row for test_x rendered");
        // The `4` should be rendered somewhere after `mocks` and before
        // `smells` — confirm the row contains the stubs value.
        assert!(row.contains(" 4 "), "expected stubs value 4 in row, got: {row:?}");
    }

    #[test]
    fn render_includes_stubs_column_in_file_table() {
        // Build an inventory whose only file has a non-zero stubs_count and
        // sits in `top_suspicious.files`.
        let mut inv = empty_inv();
        let t = make_test("tests/a.py::test_x", 0.5, 1, 0);
        let file_path = "tests/a.py".to_string();
        let file = FileRecord {
            path: PathBuf::from(&file_path),
            test_function_count: 1,
            assertion_count: 1,
            mock_construction_count: 0,
            patch_decorator_count: 0,
            stubs_count: 7,
            fixture_count: 0,
            smell_hits: Vec::new(),
        };
        inv.top_suspicious.test_functions = vec![t.nodeid.clone()];
        inv.test_functions = vec![t];
        inv.files = vec![file];
        inv.top_suspicious.files = vec![file_path];
        let out = render(&inv, 20);

        // Locate the files-table header (the one with `path` + `stubs`).
        let lines: Vec<&str> = out.lines().collect();
        let header = lines
            .iter()
            .find(|l| l.contains("score") && l.contains("path") && l.contains("stubs"))
            .expect("files header with stubs column");
        let mocks_at = header.find("mocks").expect("mocks present");
        let stubs_at = header.find("stubs").expect("stubs present");
        let smells_at = header.find("smells").expect("smells present");
        assert!(
            mocks_at < stubs_at && stubs_at < smells_at,
            "expected files column order mocks < stubs < smells, got header: {header:?}"
        );

        // The file-table data row carries `7` in the stubs column. (The
        // test-table also mentions `tests/a.py` via the nodeid, so search
        // for a row that does NOT carry `::test_x` to disambiguate.)
        let row = lines
            .iter()
            .find(|l| l.contains("tests/a.py") && !l.contains("::test_x") && !l.contains("score"))
            .expect("file-table data row for tests/a.py rendered");
        assert!(row.contains(" 7 "), "expected stubs value 7 in row, got: {row:?}");
    }

    #[test]
    fn render_title_uses_basename_alone_when_matches_project_name() {
        // basename(path) == project.name → single-token title.
        let project =
            Project { path: PathBuf::from("/home/u/widgets"), name: "widgets".to_string() };
        let mut out = String::new();
        render_title(&mut out, &project);
        let first_line = out.lines().next().expect("title line present");
        assert_eq!(first_line, "pycoati audit — widgets");
    }

    #[test]
    fn render_title_appends_project_name_when_basename_differs() {
        // basename(path) != project.name → "<basename> (<project.name>)".
        let project = Project {
            path: PathBuf::from("/home/u/zazzy-thunder"),
            name: "thunder_pkg".to_string(),
        };
        let mut out = String::new();
        render_title(&mut out, &project);
        let first_line = out.lines().next().expect("title line present");
        assert_eq!(first_line, "pycoati audit — zazzy-thunder (thunder_pkg)");
        // Underline matches the title's char-count.
        let underline = out.lines().nth(1).expect("underline line present");
        assert_eq!(underline.chars().count(), first_line.chars().count());
    }

    #[test]
    fn render_title_falls_back_to_project_name_when_path_has_no_basename() {
        // A root-like path with no file_name() falls back to the project name.
        let project = Project { path: PathBuf::from("/"), name: "demo".to_string() };
        let mut out = String::new();
        render_title(&mut out, &project);
        let first_line = out.lines().next().expect("title line present");
        assert_eq!(first_line, "pycoati audit — demo");
    }

    #[test]
    fn render_workspace_emits_header_and_per_member_sections() {
        use crate::{ToolInfo, WorkspaceInventory};

        let mut a = empty_inv();
        a.project = Project { path: PathBuf::from("/ws/pkg_a"), name: "pkg_a".to_string() };
        let mut b = empty_inv();
        b.project = Project { path: PathBuf::from("/ws/pkg_b"), name: "pkg_b".to_string() };

        let ws = WorkspaceInventory {
            schema_version: "3".to_string(),
            workspace_root: PathBuf::from("/ws"),
            members: vec![a, b],
            tool: ToolInfo::with_runtime(false, false),
        };
        let out = render_workspace(&ws, 5);

        assert!(
            out.contains("pycoati workspace audit — ws (2 members)"),
            "expected workspace header naming basename + count, got:\n{out}"
        );
        assert!(out.contains("Member: pkg_a"), "missing pkg_a section, got:\n{out}");
        assert!(out.contains("Member: pkg_b"), "missing pkg_b section, got:\n{out}");
        // Per-member content is the existing render — assert at least one
        // recognisable substring shows up so we haven't accidentally
        // bypassed the member renderer.
        assert!(out.contains("Suite"), "expected per-member Suite section, got:\n{out}");
    }

    #[test]
    fn render_truncates_at_top_n() {
        let mut inv = empty_inv();
        let t1 = make_test("tests/a.py::t1", 0.9, 1, 0);
        let t2 = make_test("tests/a.py::t2", 0.8, 1, 0);
        let t3 = make_test("tests/a.py::t3", 0.7, 1, 0);
        // top_suspicious lists all three but caller asks for 2 — render
        // should only emit two data rows.
        inv.top_suspicious.test_functions =
            vec![t1.nodeid.clone(), t2.nodeid.clone(), t3.nodeid.clone()];
        inv.test_functions = vec![t1, t2, t3];
        let out = render(&inv, 2);
        assert!(out.contains("::t1"));
        assert!(out.contains("::t2"));
        assert!(!out.contains("::t3"), "row beyond top_n must not render, got:\n{out}");
    }
}
