//! Per-fixture setup time (`--fixture-timing`).
//!
//! pytest's `--durations` report has no fixture breakdown, so this injects a
//! small plugin (`pycoati_fixture_timing.py`, embedded in the binary) into
//! the durations run and reads back the JSON it writes. The plugin lives in a
//! temporary directory put on `PYTHONPATH`; nothing is installed into the
//! audited project's environment.
//!
//! Failures degrade to `None` plus a `tracing::warn!`, like every other
//! pytest-derived figure.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use anyhow::{Context, Result};

use crate::FixtureTiming;

const PLUGIN_SOURCE: &str = include_str!("pycoati_fixture_timing.py");
const PLUGIN_MODULE: &str = "pycoati_fixture_timing";
/// Read by the plugin; keep the two in step.
const REPORT_DIR_VAR: &str = "PYCOATI_FIXTURE_TIMING_DIR";

/// The plugin laid out on disk for one pytest run. Dropping it removes the
/// files.
pub struct Plugin {
    module_dir: tempfile::TempDir,
    report_dir: tempfile::TempDir,
}

impl Plugin {
    /// Write the plugin out. `None`, after a warning, when that fails: the
    /// run then goes ahead without it.
    pub fn install() -> Option<Self> {
        Self::try_install()
            .inspect_err(|err| {
                tracing::warn!(error = %format!("{err:#}"), "cannot time fixtures; leaving fixture_timings = null");
            })
            .ok()
    }

    fn try_install() -> Result<Self> {
        let module_dir = tempfile::tempdir().context("failed to create the plugin directory")?;
        let report_dir = tempfile::tempdir().context("failed to create the report directory")?;
        std::fs::write(module_dir.path().join(format!("{PLUGIN_MODULE}.py")), PLUGIN_SOURCE)
            .context("failed to write the pytest plugin")?;
        Ok(Self { module_dir, report_dir })
    }

    /// The pytest arguments that load the plugin.
    pub fn args() -> [String; 2] {
        ["-p".to_string(), PLUGIN_MODULE.to_string()]
    }

    /// The environment the plugin needs: its directory ahead of the caller's
    /// own `PYTHONPATH`, and where to write.
    pub fn envs(&self) -> [(&'static str, OsString); 2] {
        let inherited = std::env::var_os("PYTHONPATH");
        [
            ("PYTHONPATH", prepend_path(self.module_dir.path(), inherited)),
            (REPORT_DIR_VAR, self.report_dir.path().into()),
        ]
    }

    /// Read back what the run measured, costliest fixture first. `None`,
    /// after a warning, when pytest never got far enough to report or a
    /// report is unreadable.
    pub fn collect(&self) -> Option<Vec<FixtureTiming>> {
        match read_reports(self.report_dir.path()) {
            Ok(Some(timings)) => Some(timings),
            Ok(None) => {
                tracing::warn!(
                    "pytest wrote no fixture timings (it did not start, or the interpreter ignores PYTHONPATH); leaving fixture_timings = null"
                );
                None
            }
            Err(err) => {
                tracing::warn!(error = %format!("{err:#}"), "unreadable fixture timings; leaving fixture_timings = null");
                None
            }
        }
    }
}

/// `dir`, then the entries of `inherited`. An empty `PYTHONPATH` means unset,
/// so it must not turn into an empty entry (the current directory).
fn prepend_path(dir: &Path, inherited: Option<OsString>) -> OsString {
    let mut joined = dir.as_os_str().to_os_string();
    if let Some(rest) = inherited.filter(|p| !p.is_empty()) {
        joined.push(if cfg!(windows) { ";" } else { ":" });
        joined.push(rest);
    }
    joined
}

/// Merge every report in `dir`; `None` when there is none.
fn read_reports(dir: &Path) -> Result<Option<Vec<FixtureTiming>>> {
    let mut reports: Vec<Vec<FixtureTiming>> = Vec::new();
    for entry in std::fs::read_dir(dir).context("failed to list the reports")? {
        let path = entry.context("failed to list the reports")?.path();
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        reports.push(
            serde_json::from_str(&raw)
                .with_context(|| format!("failed to parse {}", path.display()))?,
        );
    }
    Ok((!reports.is_empty()).then(|| merge(reports)))
}

/// Add up the per-process reports, costliest fixture first. Under
/// pytest-xdist each worker sets a session fixture up for itself, so its
/// setups add up to more than one.
fn merge(reports: Vec<Vec<FixtureTiming>>) -> Vec<FixtureTiming> {
    let mut merged: BTreeMap<(String, String, String), FixtureTiming> = BTreeMap::new();
    for timing in reports.into_iter().flatten() {
        let key = (timing.name.clone(), timing.defined_at.clone(), timing.scope.clone());
        merged
            .entry(key)
            .and_modify(|sum| {
                sum.setup_count += timing.setup_count;
                sum.total_seconds += timing.total_seconds;
                sum.test_count += timing.test_count;
            })
            .or_insert(timing);
    }
    let mut ranked: Vec<FixtureTiming> = merged.into_values().collect();
    // Stable, so ties keep the map's name order.
    ranked.sort_by(|a, b| b.total_seconds.total_cmp(&a.total_seconds));
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timing(name: &str, setups: u64, seconds: f64, tests: u64) -> FixtureTiming {
        FixtureTiming {
            name: name.to_string(),
            scope: "session".to_string(),
            defined_at: "tests/conftest.py:3".to_string(),
            setup_count: setups,
            total_seconds: seconds,
            test_count: tests,
        }
    }

    #[test]
    fn worker_reports_add_up_and_rank_by_time() {
        let merged = merge(vec![
            vec![timing("db", 1, 0.5, 3), timing("slow", 1, 0.75, 1)],
            vec![],
            vec![timing("db", 1, 0.5, 4)],
        ]);
        let rows: Vec<_> = merged
            .iter()
            .map(|t| (t.name.as_str(), t.setup_count, t.total_seconds, t.test_count))
            .collect();
        assert_eq!(rows, [("db", 2, 1.0, 7), ("slow", 1, 0.75, 1)]);
    }

    #[test]
    fn no_report_is_not_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_reports(dir.path()).unwrap().is_none());
        std::fs::write(dir.path().join("1.json"), "[]").unwrap();
        assert_eq!(read_reports(dir.path()).unwrap().map(|t| t.len()), Some(0));
        std::fs::write(dir.path().join("2.json"), "[{").unwrap();
        assert!(read_reports(dir.path()).is_err(), "a truncated report is not dropped silently");
    }

    #[test]
    fn inherited_pythonpath_is_kept_after_the_plugin() {
        let sep = if cfg!(windows) { ";" } else { ":" };
        let join = |inherited: Option<&str>| {
            prepend_path(Path::new("/plugin"), inherited.map(OsString::from))
        };
        assert_eq!(join(None), "/plugin");
        assert_eq!(join(Some("")), "/plugin");
        assert_eq!(join(Some("src")), format!("/plugin{sep}src").as_str());
    }
}
