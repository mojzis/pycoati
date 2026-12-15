//! The cost view (issue #58) end to end, against `tests/fixtures/cost_view`:
//! a 4 x 4 x 4 parametrized grid whose cases each spend their time in a
//! function-scoped fixture, next to one test with a single slower call.
//!
//! The pytest-path tests self-skip when pytest is not importable, like
//! `pytest_integration.rs`. Each drives one pytest run (coverage off) so the
//! file stays fast.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::path::Path;

use assert_cmd::Command;
use serde_json::Value;

mod common;
use common::{copy_fixture_tree, integration_python, pytest_available, stage_fixture};

const GRID: &str = "tests/test_grid.py::test_rule_through_db";

fn audit(root: &Path, extra: &[&str]) -> Value {
    let assert = Command::cargo_bin("pycoati")
        .expect("binary built")
        .arg(root)
        .args(extra)
        .assert()
        .success();
    serde_json::from_slice(&assert.get_output().stdout).expect("stdout is valid JSON")
}

fn test_record<'v>(inv: &'v Value, nodeid: &str) -> &'v Value {
    inv["test_functions"]
        .as_array()
        .expect("test_functions array")
        .iter()
        .find(|t| t["nodeid"] == nodeid)
        .unwrap_or_else(|| panic!("no test record {nodeid}"))
}

/// Static case counts: the literal grid, and the comprehension that is not.
fn assert_static_counts(inv: &Value) {
    assert_eq!(test_record(inv, GRID)["static_case_count"], 64);
    assert_eq!(test_record(inv, "tests/test_grid.py::test_slow_call")["static_case_count"], 1);
    assert_eq!(
        test_record(inv, "tests/test_grid.py::test_non_literal_grid")["static_case_count"],
        Value::Null,
        "a non-literal grid must not guess a count"
    );
    assert_eq!(
        test_record(inv, "tests/nested/test_flavours.py::test_flavoured")["static_case_count"],
        Value::Null,
        "a conftest fixture with params= multiplies the cases"
    );
}

/// The measured view: the grid ranks first on summed time, with its case
/// count, a high setup share and the fixture-dominated flag.
fn assert_measured_cost(inv: &Value) {
    let costly = inv["suite"]["costly_functions"].as_array().expect("costly_functions array");
    let top = &costly[0];
    assert_eq!(top["nodeid"], GRID, "the grid ranks first by summed time: {costly:#?}");
    assert_eq!(top["case_count"], 64);
    let setup_share = top["setup_share"].as_f64().expect("setup_share");
    assert!(setup_share >= 0.8, "setup dominates the grid, got {setup_share}");
    assert_eq!(top["fixture_dominated"], true);
    let total = top["total_seconds"].as_f64().expect("total_seconds");
    let parts = ["setup_seconds", "call_seconds", "teardown_seconds"]
        .iter()
        .map(|k| top[*k].as_f64().expect("stage seconds"))
        .sum::<f64>();
    assert!((total - parts).abs() < 1e-9, "total is the sum of its stages");

    let flavoured = costly
        .iter()
        .find(|f| f["nodeid"] == "tests/nested/test_flavours.py::test_flavoured")
        .expect("the params fixture test is measured");
    assert_eq!(flavoured["case_count"], 2);
    let fixture_share = top["fixture_share"].as_f64().expect("fixture_share");
    assert!(fixture_share >= setup_share);

    let slow = costly
        .iter()
        .find(|f| f["nodeid"] == "tests/test_grid.py::test_slow_call")
        .expect("the slow call is measured");
    assert_eq!(slow["case_count"], 1);
    assert_eq!(slow["fixture_dominated"], false);
    assert!(top["total_seconds"].as_f64() > slow["total_seconds"].as_f64());

    // The per-item list now carries every stage, and `seconds` is their sum.
    let first = &inv["suite"]["slowest_tests"][0];
    let stages = first["setup_seconds"].as_f64().unwrap()
        + first["call_seconds"].as_f64().unwrap()
        + first["teardown_seconds"].as_f64().unwrap();
    assert!((first["seconds"].as_f64().unwrap() - stages).abs() < 1e-9);
}

fn assert_database_share(inv: &Value) {
    let shares = inv["suite"]["marker_shares"].as_array().expect("marker_shares array");
    assert_eq!(shares.len(), 1);
    assert_eq!(shares[0]["marker"], "database");
    assert_eq!(shares[0]["test_count"], 64);
    let share = shares[0]["runtime_share"].as_f64().expect("runtime_share measured");
    assert!(share > 0.0 && share < 1.0, "the grid is part of the runtime, got {share}");
}

#[test]
fn static_mode_counts_literal_grids() {
    let (_tmp, root) = stage_fixture("cost_view");
    let inv = audit(&root, &["--static-only"]);
    assert_static_counts(&inv);
    assert_eq!(inv["suite"]["costly_functions"], Value::Array(vec![]));
    assert_eq!(inv["suite"]["marker_shares"], Value::Array(vec![]));
}

#[test]
fn static_pretty_view_ranks_by_case_count() {
    let (_tmp, root) = stage_fixture("cost_view");
    let assert = Command::cargo_bin("pycoati")
        .expect("binary built")
        .arg(&root)
        .args(["--static-only", "--format", "pretty"])
        .assert()
        .success();
    let out = String::from_utf8(assert.get_output().stdout.clone()).expect("utf-8");
    assert!(out.contains("Top costly functions (static case count, not time)"), "got:\n{out}");
    assert!(out.contains(&format!("     64  {GRID}\n")), "got:\n{out}");
    assert!(
        out.contains(
            "  grid size unknown (2): cases not countable from the source\n\
             \x20   tests/nested/test_flavours.py::test_flavoured\n\
             \x20   tests/test_grid.py::test_non_literal_grid\n"
        ),
        "got:\n{out}"
    );
}

#[test]
fn measured_cost_ranks_functions_by_summed_time() {
    let python = integration_python();
    if !pytest_available(&python) {
        eprintln!("SKIPPED: pytest not available via `{python}`");
        return;
    }
    let (_tmp, root) = stage_fixture("cost_view");
    let inv = audit(&root, &["--python", &python, "--no-coverage", "--cost-marker", "database"]);
    assert_eq!(inv["tool"]["ran_pytest"], true);
    assert_static_counts(&inv);
    assert_measured_cost(&inv);
    assert_database_share(&inv);
}

#[test]
fn workspace_members_carry_the_cost_view() {
    let python = integration_python();
    if !pytest_available(&python) {
        eprintln!("SKIPPED: pytest not available via `{python}`");
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("ws");
    let member = ws.join("packages/cost_view");
    std::fs::create_dir_all(&member).expect("member dir");
    std::fs::write(
        ws.join("pyproject.toml"),
        "[project]\nname = \"ws\"\nversion = \"0.0.0\"\n\n\
         [tool.uv.workspace]\nmembers = [\"packages/*\"]\n\n\
         [tool.pytest.ini_options]\nmarkers = [\"database: simulated database\"]\n",
    )
    .expect("write workspace pyproject");
    copy_fixture_tree(&common::fixture_path("tests/fixtures/cost_view"), &member);

    let inv = audit(
        &ws,
        &[
            "--python",
            &python,
            "--no-coverage",
            "--member-cwd",
            "member",
            "--cost-marker",
            "database",
        ],
    );
    let members = inv["members"].as_array().expect("workspace members");
    assert_eq!(members.len(), 1);
    assert_static_counts(&members[0]);
    assert_measured_cost(&members[0]);
    assert_database_share(&members[0]);
}
