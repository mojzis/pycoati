//! `--fixture-timing` (issue #59) end to end, against
//! `tests/fixtures/fixture_timing`: a function-scoped 10 ms fixture under a
//! 64-case grid, a session-scoped one shared by several tests, a fixture that
//! builds another from its own body, and an override of a parent fixture.
//!
//! Self-skips when pytest is not importable, like `pytest_integration.rs`.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::path::Path;

use assert_cmd::Command;
use serde_json::Value;

mod common;
use common::{integration_python, pytest_available, stage_fixture};

fn audit(root: &Path, python: &str, extra: &[&str]) -> String {
    let assert = Command::cargo_bin("pycoati")
        .expect("binary built")
        .arg(root)
        .args(["--python", python, "--no-coverage"])
        .args(extra)
        .assert()
        .success();
    String::from_utf8(assert.get_output().stdout.clone()).expect("utf-8")
}

/// The interpreter to test with, or `None` (after saying so) to skip.
fn python_or_skip() -> Option<String> {
    let python = integration_python();
    if pytest_available(&python) {
        return Some(python);
    }
    eprintln!("SKIPPED: pytest not available via `{python}`");
    None
}

/// The one record of the fixture `name` defined in `file`.
fn timing<'v>(inv: &'v Value, name: &str, file: &str) -> &'v Value {
    let all = inv["suite"]["fixture_timings"].as_array().expect("fixture_timings array");
    let found: Vec<&Value> = all
        .iter()
        .filter(|f| {
            f["name"] == name
                && f["defined_at"].as_str().unwrap().rsplit_once(':').unwrap().0 == file
        })
        .collect();
    assert_eq!(found.len(), 1, "one record for {name} in {file}: {all:#?}");
    found[0]
}

fn assert_counts(record: &Value, scope: &str, setups: u64, tests: u64) {
    assert_eq!(record["scope"], scope, "{record}");
    assert_eq!(record["setup_count"], setups, "{record}");
    assert_eq!(record["test_count"], tests, "{record}");
}

#[test]
fn fixtures_are_timed_per_setup() {
    let Some(python) = python_or_skip() else { return };
    let (_tmp, root) = stage_fixture("fixture_timing");
    let inv: Value = serde_json::from_str(&audit(&root, &python, &["--fixture-timing"])).unwrap();
    let conftest = "tests/conftest.py";

    // 64 cases of 10 ms. Sleeping never undershoots; the slack above is for
    // a loaded machine. The skipped test never requested it.
    let db = timing(&inv, "seeded_db", conftest);
    assert_counts(db, "function", 64, 64);
    let seconds = db["total_seconds"].as_f64().unwrap();
    assert!((0.63..2.0).contains(&seconds), "about 0.64 s, got {seconds}");

    // Requested through `client` and by argument. The third test fetches the
    // already-built fixture from its body, and reusing one triggers no setup hook.
    let server = timing(&inv, "server", conftest);
    assert_counts(server, "session", 1, 2);
    let server_seconds = server["total_seconds"].as_f64().unwrap();
    assert!(server_seconds >= 0.299, "got {server_seconds}");

    // `client` builds `server` in its body; that time is not counted twice.
    let client = timing(&inv, "client", conftest);
    assert_counts(client, "function", 1, 1);
    let client_seconds = client["total_seconds"].as_f64().unwrap();
    assert!(
        (0.009..server_seconds).contains(&client_seconds),
        "own time only, got {client_seconds}"
    );

    // An override and the fixture it builds on are separate records.
    assert_counts(timing(&inv, "settings", conftest), "function", 2, 2);
    assert_counts(timing(&inv, "settings", "tests/sub/conftest.py"), "function", 1, 1);

    let all = inv["suite"]["fixture_timings"].as_array().unwrap();
    assert_eq!(all[0]["name"], "seeded_db", "ranked by total time");
    assert!(
        !all.iter().any(|f| f["name"] == "a" || f["name"] == "b"),
        "parametrize arguments are not fixtures: {all:#?}"
    );

    // The run the plugin rides on still yields everything it did.
    assert_eq!(inv["suite"]["test_count"], 70);
    assert_eq!(inv["suite"]["costly_functions"][0]["case_count"], 64);
}

#[test]
fn pretty_view_lists_top_costly_fixtures() {
    let Some(python) = python_or_skip() else { return };
    let (_tmp, root) = stage_fixture("fixture_timing");
    let out = audit(&root, &python, &["--fixture-timing", "--format", "pretty"]);
    let section = out.split("Top costly fixtures").nth(1).expect("section present");
    let first_row = section.lines().nth(3).expect("a row after the header");
    let cells: Vec<&str> = first_row.split_whitespace().collect();
    assert_eq!(cells[1..5], ["64", "64", "function", "seeded_db"], "got:\n{out}");
}

#[test]
fn without_the_flag_fixtures_are_not_timed() {
    let Some(python) = python_or_skip() else { return };
    let (_tmp, root) = stage_fixture("fixture_timing");
    let inv: Value = serde_json::from_str(&audit(&root, &python, &[])).unwrap();
    assert_eq!(inv["tool"]["ran_pytest"], true);
    assert_eq!(inv["suite"]["fixture_timings"], Value::Null);
    let pretty = audit(&root, &python, &["--format", "pretty"]);
    assert!(!pretty.contains("Top costly fixtures"), "got:\n{pretty}");
}

#[test]
fn a_run_that_cannot_start_leaves_fixture_timings_null() {
    let Some(python) = python_or_skip() else { return };
    let (_tmp, root) = stage_fixture("fixture_timing");
    let out = audit(&root, &python, &["--fixture-timing", "--pytest-args=--no-such-option"]);
    let inv: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(inv["suite"]["fixture_timings"], Value::Null, "not measured is not `[]`");
}

#[test]
fn a_double_dash_in_pytest_args_does_not_swallow_the_plugin() {
    let Some(python) = python_or_skip() else { return };
    let (_tmp, root) = stage_fixture("fixture_timing");
    let out = audit(&root, &python, &["--fixture-timing", "--pytest-args=--"]);
    let inv: Value = serde_json::from_str(&out).unwrap();
    assert_counts(timing(&inv, "seeded_db", "tests/conftest.py"), "function", 64, 64);
}

/// `python -I` ignores `PYTHONPATH`, so pytest cannot import the plugin and
/// aborts. That costs the fixture timings, not the durations.
#[cfg(unix)]
#[test]
fn an_unloadable_plugin_keeps_the_other_timings() {
    use std::os::unix::fs::PermissionsExt;

    let Some(python) = python_or_skip() else { return };
    let (tmp, root) = stage_fixture("fixture_timing");
    let wrapper = tmp.path().join("isolated-python");
    std::fs::write(&wrapper, format!("#!/bin/sh\nexec {python} -I \"$@\"\n")).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = audit(&root, wrapper.to_str().unwrap(), &["--fixture-timing"]);
    let inv: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(inv["suite"]["fixture_timings"], Value::Null);
    assert_eq!(inv["suite"]["costly_functions"][0]["case_count"], 64);
}
