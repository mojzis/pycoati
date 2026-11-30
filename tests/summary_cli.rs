//! CLI-level tests for `--format summary`: the compact per-project view an
//! agent is briefed with (issue 43). The line-level layout is pinned by the
//! unit tests in `src/summary.rs`; these check the flag end to end.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use assert_cmd::Command;
use predicates::prelude::*;

mod common;
use common::fixture_path;

/// `pycoati <fixture> --static-only --format summary <extra…>`, as stdout.
fn summary_of(fixture: &str, extra: &[&str]) -> String {
    let assert = Command::cargo_bin("pycoati")
        .expect("binary built")
        .arg(fixture_path(fixture))
        .args(["--static-only", "--format", "summary"])
        .args(extra)
        .assert()
        .success();
    String::from_utf8(assert.get_output().stdout.clone()).expect("utf-8 stdout")
}

/// The same scan as JSON, for comparing the summary against its source.
fn inventory_of(fixture: &str) -> serde_json::Value {
    let assert = Command::cargo_bin("pycoati")
        .expect("binary built")
        .arg(fixture_path(fixture))
        .arg("--static-only")
        .assert()
        .success();
    serde_json::from_slice(&assert.get_output().stdout).expect("json stdout")
}

#[test]
fn summary_lists_the_shortlist_with_scores() {
    let summary = summary_of("tests/fixtures/project", &[]);
    let inv = inventory_of("tests/fixtures/project");

    assert!(summary.starts_with("pycoati summary — project"), "got: {summary}");
    assert!(
        summary
            .contains("tests n/a, runtime n/a, coverage n/a, ran_pytest false, ran_coverage false"),
        "a static scan must say nothing ran, got: {summary}"
    );

    let shortlist = inv["top_suspicious"]["test_functions"].as_array().expect("shortlist");
    assert!(!shortlist.is_empty(), "the fixture is expected to have candidates");
    for nodeid in shortlist {
        let nodeid = nodeid.as_str().expect("nodeid");
        let score = inv["test_functions"]
            .as_array()
            .expect("tests")
            .iter()
            .find(|t| t["nodeid"] == nodeid)
            .expect("shortlisted test has a record")["suspicion_score"]
            .as_f64()
            .expect("score");
        let row = format!("  {score:.2}  {nodeid}\n");
        assert!(summary.contains(&row), "missing row {row:?} in: {summary}");
    }
}

#[test]
fn summary_is_much_smaller_than_the_inventory() {
    let summary = summary_of("tests/fixtures/project", &[]);
    let json = serde_json::to_string_pretty(&inventory_of("tests/fixtures/project")).expect("json");
    assert!(
        summary.len() * 5 < json.len(),
        "summary is {} bytes against {} of inventory",
        summary.len(),
        json.len()
    );
}

#[test]
fn summary_honours_top_suspicious() {
    let summary = summary_of("tests/fixtures/project", &["--top-suspicious", "1"]);
    let rows = summary.lines().filter(|l| l.contains("::")).count();
    assert_eq!(rows, 1, "one shortlisted test asked for, got: {summary}");
    assert!(summary.contains("top suspicious tests (1):"), "got: {summary}");
}

#[test]
fn summary_of_a_workspace_has_one_block_per_member() {
    let summary = summary_of("tests/fixtures/uv_workspace", &[]);
    assert!(summary.starts_with("pycoati summary — uv_workspace (2 members)\n"), "got: {summary}");
    for member in ["## pkg_a\n", "## pkg_b\n"] {
        assert_eq!(summary.matches(member).count(), 1, "one `{member}` block, got: {summary}");
    }
    assert_eq!(
        summary.matches("ran_pytest false").count(),
        2,
        "each member states what ran, got: {summary}"
    );
}

#[test]
fn summary_never_carries_the_guide_footer() {
    // The summary is pasted into a prompt that already says what to do.
    let summary = summary_of("tests/fixtures/project", &[]);
    assert!(!summary.contains("next:"), "got: {summary}");
}

#[test]
fn summary_on_stdout_ends_with_exactly_one_newline() {
    let summary = summary_of("tests/fixtures/project", &[]);
    assert!(summary.ends_with('\n') && !summary.ends_with("\n\n"), "got tail: {summary:?}");
}

#[test]
fn summary_written_to_a_file_has_no_trailing_newline() {
    // The `--output` contract every format shares.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let out = dir.path().join("summary.txt");
    let stdout =
        summary_of("tests/fixtures/project", &["--output", out.to_str().expect("utf-8 path")]);
    assert!(stdout.is_empty(), "nothing goes to stdout with --output, got: {stdout}");
    let written = std::fs::read_to_string(&out).expect("read summary");
    assert!(written.starts_with("pycoati summary — project"), "got: {written}");
    assert!(!written.ends_with('\n'), "got tail: {written:?}");
}

#[test]
fn plan_does_not_take_the_summary_format() {
    Command::cargo_bin("pycoati")
        .expect("binary built")
        .arg("plan")
        .arg(fixture_path("tests/fixtures/uv_workspace"))
        .args(["--format", "summary"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("summary"));
}
