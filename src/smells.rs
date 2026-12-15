//! Mock-related smell detection.
//!
//! Two smell categories derive directly from the per-test / per-file mock
//! counts produced by Phase 1:
//!
//! - **`mock_only_assertions`** — fires when every assertion in the test (or
//!   the file's set of asserting tests) targets the Mock API.
//! - **`mock_overuse`** — fires when the test (or file) constructs / patches
//!   far more mocks than it asserts on.
//!
//! Thresholds live in [`MockSmellConfig`]; v1 uses defaults and does not
//! expose them as CLI flags.

use crate::{FileRecord, SmellHit, TestRecord};

/// Configurable thresholds for the mock-overuse smell.
///
/// Lives in the crate-private `smells` module — reachable only from inside
/// the crate. v1 does not expose these thresholds as CLI flags; every caller
/// today uses [`MockSmellConfig::default`]. Exposing the knob is a contract
/// change to land alongside whatever surface (CLI flag, env var, `--config`
/// file) the user-facing tuning ends up using.
#[derive(Debug, Clone, Copy)]
pub struct MockSmellConfig {
    /// Minimum mocks-vs-asserts spread before `mock_overuse` fires. Acts as
    /// a floor so tests with zero or one assertion don't trip the heuristic
    /// just because the mock count is small but non-zero.
    pub mock_overuse_floor: u64,
    /// Ratio of `(mocks + patches) / max(asserts, 1)` that must be exceeded
    /// (strict `>`) for `mock_overuse` to fire.
    pub mock_overuse_ratio: f64,
}

impl Default for MockSmellConfig {
    fn default() -> Self {
        Self { mock_overuse_floor: 2, mock_overuse_ratio: 2.0 }
    }
}

/// Smell category: every assertion targets the Mock API.
const MOCK_ONLY_ASSERTIONS: &str = "mock_only_assertions";
/// Smell category: more mocks than the assertions can justify.
const MOCK_OVERUSE: &str = "mock_overuse";

/// Every category [`derive_test_smells`] can emit for one test. Its length
/// is the most smell hits a test can carry, which is where the score's
/// smell-density term saturates (`suspicion::score_test`).
pub const PER_TEST_SMELL_CATEGORIES: &[&str] = &[MOCK_ONLY_ASSERTIONS, MOCK_OVERUSE];

/// Derive the per-test smell hits for one [`TestRecord`].
///
/// Returns a fresh list; callers append it into `test.smell_hits`.
pub fn derive_test_smells(test: &TestRecord, config: &MockSmellConfig) -> Vec<SmellHit> {
    let mut hits = Vec::new();

    if test.only_asserts_on_mock && test.assertion_count > 0 {
        hits.push(SmellHit {
            category: MOCK_ONLY_ASSERTIONS.to_string(),
            test: Some(test.nodeid.clone()),
            line: test.line,
            evidence: format!("all {} asserts on Mock API", test.assertion_count),
        });
    }

    // Per-test `mock_overuse` consumes the same three disjoint counts as the
    // file scope. `patch_call_count` is deliberately absent: every site it
    // counts is already in `mock_construction_count` or `stubs_count`.
    let test_mocks = test
        .mock_construction_count
        .saturating_add(test.patch_decorator_count)
        .saturating_add(test.stubs_count);
    // Helper sites are non-mock assertions too: three mocks checked by three
    // `assert_frame_equal` calls are as balanced as three mocks and three
    // `assert`s.
    let test_asserts = test.assertion_count.saturating_add(test.helper_assertion_count);
    if mock_overuse_fires(test_mocks, test_asserts, config) {
        hits.push(SmellHit {
            category: MOCK_OVERUSE.to_string(),
            test: Some(test.nodeid.clone()),
            line: test.line,
            evidence: format!("{test_mocks} mocks, {test_asserts} assertions"),
        });
    }

    hits
}

/// Derive the per-file smell hits for one [`FileRecord`].
///
/// The file-level `mock_only_assertions` smell fires only when **every** test
/// in the file that has at least one assertion has `only_asserts_on_mock =
/// true`. Tests with zero asserts are excluded from the predicate. (A file
/// of all-zero-assert tests does not fire `mock_only_assertions`.)
///
/// `mock_overuse` at file level uses the per-file aggregates emitted by the
/// parser, plus the file's tests' `helper_assertion_count` in the
/// denominator.
pub fn derive_file_smells(
    file: &FileRecord,
    tests_in_file: &[&TestRecord],
    config: &MockSmellConfig,
) -> Vec<SmellHit> {
    let mut hits = Vec::new();

    // A test verifying only through helpers still verifies: it counts as an
    // asserting test, and it is never mock-only.
    let asserting: Vec<&&TestRecord> = tests_in_file
        .iter()
        .filter(|t| t.assertion_count > 0 || t.helper_assertion_count > 0)
        .collect();
    if !asserting.is_empty() && asserting.iter().all(|t| t.only_asserts_on_mock) {
        hits.push(SmellHit {
            category: MOCK_ONLY_ASSERTIONS.to_string(),
            test: None,
            line: 0,
            evidence: "all asserting tests assert only on Mock API".to_string(),
        });
    }

    let file_mocks = file
        .mock_construction_count
        .saturating_add(file.patch_decorator_count)
        .saturating_add(file.stubs_count);
    let file_helpers: u64 = tests_in_file.iter().map(|t| t.helper_assertion_count).sum();
    let file_asserts = file.assertion_count.saturating_add(file_helpers);
    if mock_overuse_fires(file_mocks, file_asserts, config) {
        hits.push(SmellHit {
            category: MOCK_OVERUSE.to_string(),
            test: None,
            line: 0,
            evidence: format!("{file_mocks} mocks, {file_asserts} assertions"),
        });
    }

    hits
}

/// Shared `mock_overuse` predicate.
///
/// Fires when `mocks > max(asserts, floor)` AND `mocks / max(asserts, 1) >
/// ratio`. Both comparisons strict.
fn mock_overuse_fires(mocks: u64, asserts: u64, config: &MockSmellConfig) -> bool {
    let bound = asserts.max(config.mock_overuse_floor);
    if mocks <= bound {
        return false;
    }
    let denom = asserts.max(1) as f64;
    (mocks as f64) / denom > config.mock_overuse_ratio
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn make_test(nodeid: &str) -> TestRecord {
        TestRecord {
            nodeid: nodeid.to_string(),
            file: PathBuf::from("tests/test_x.py"),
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
            suspicion_score: 0.0,
            fingerprint: None,
            accepted_signals: Vec::new(),
            static_case_count: Some(1),
        }
    }

    fn make_file(path: &str) -> FileRecord {
        FileRecord {
            path: PathBuf::from(path),
            test_function_count: 0,
            assertion_count: 0,
            mock_construction_count: 0,
            patch_decorator_count: 0,
            stubs_count: 0,
            fixture_count: 0,
            smell_hits: Vec::new(),
        }
    }

    #[test]
    fn mock_only_assertions_fires_when_only_asserts_on_mock_and_count_gt_zero() {
        let mut t = make_test("a::t");
        t.only_asserts_on_mock = true;
        t.assertion_count = 3;
        let hits = derive_test_smells(&t, &MockSmellConfig::default());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].category, "mock_only_assertions");
        assert_eq!(hits[0].evidence, "all 3 asserts on Mock API");
    }

    #[test]
    fn mock_only_assertions_does_not_fire_when_count_is_zero() {
        let mut t = make_test("a::t");
        t.only_asserts_on_mock = true;
        t.assertion_count = 0;
        let hits = derive_test_smells(&t, &MockSmellConfig::default());
        assert!(hits.iter().all(|h| h.category != "mock_only_assertions"));
    }

    #[test]
    fn mock_only_assertions_does_not_fire_when_only_asserts_on_mock_false() {
        let mut t = make_test("a::t");
        t.only_asserts_on_mock = false;
        t.assertion_count = 5;
        let hits = derive_test_smells(&t, &MockSmellConfig::default());
        assert!(hits.iter().all(|h| h.category != "mock_only_assertions"));
    }

    #[test]
    fn mock_overuse_fires_strict_inequality() {
        // 3 mocks, 1 assert. bound = max(1, 2) = 2. 3 > 2 ✓.
        // ratio = 3 / 1 = 3.0. 3.0 > 2.0 ✓.
        assert!(mock_overuse_fires(3, 1, &MockSmellConfig::default()));
    }

    #[test]
    fn mock_overuse_does_not_fire_on_boundary() {
        // 2 mocks, 2 asserts. bound = max(2, 2) = 2. 2 > 2 false → no fire.
        assert!(!mock_overuse_fires(2, 2, &MockSmellConfig::default()));
    }

    #[test]
    fn mock_overuse_respects_floor() {
        // 1 mock, 0 asserts. bound = max(0, 2) = 2. 1 > 2 false → no fire.
        assert!(!mock_overuse_fires(1, 0, &MockSmellConfig::default()));
    }

    #[test]
    fn mock_overuse_respects_ratio() {
        // 3 mocks, 2 asserts. bound = max(2, 2) = 2. 3 > 2 ✓.
        // ratio = 3 / 2 = 1.5. 1.5 > 2.0 false → no fire.
        assert!(!mock_overuse_fires(3, 2, &MockSmellConfig::default()));
    }

    #[test]
    fn file_level_mock_only_fires_when_all_asserting_tests_only_mock() {
        let mut t1 = make_test("a::t1");
        t1.only_asserts_on_mock = true;
        t1.assertion_count = 2;
        let mut t2 = make_test("a::t2");
        t2.only_asserts_on_mock = true;
        t2.assertion_count = 1;
        // Zero-assert test is excluded from the predicate.
        let t3 = make_test("a::t3");
        let f = make_file("a");
        let refs: Vec<&TestRecord> = vec![&t1, &t2, &t3];
        let hits = derive_file_smells(&f, &refs, &MockSmellConfig::default());
        assert!(hits.iter().any(|h| h.category == "mock_only_assertions"));
        // File-level hits set test = None, line = 0.
        let hit = hits.iter().find(|h| h.category == "mock_only_assertions").unwrap();
        assert_eq!(hit.test, None);
        assert_eq!(hit.line, 0);
    }

    #[test]
    fn file_level_mock_only_does_not_fire_when_no_asserting_tests() {
        let t = make_test("a::t");
        let f = make_file("a");
        let refs: Vec<&TestRecord> = vec![&t];
        let hits = derive_file_smells(&f, &refs, &MockSmellConfig::default());
        assert!(hits.iter().all(|h| h.category != "mock_only_assertions"));
    }

    #[test]
    fn file_level_mock_overuse_uses_file_aggregates() {
        let mut f = make_file("a");
        f.mock_construction_count = 5;
        f.patch_decorator_count = 0;
        f.assertion_count = 1;
        let refs: Vec<&TestRecord> = Vec::new();
        let hits = derive_file_smells(&f, &refs, &MockSmellConfig::default());
        assert!(hits.iter().any(|h| h.category == "mock_overuse"));
        let hit = hits.iter().find(|h| h.category == "mock_overuse").unwrap();
        assert_eq!(hit.evidence, "5 mocks, 1 assertions");
    }

    #[test]
    fn per_test_mock_overuse_consumes_stubs_count() {
        // No `@patch` decorators, but four fixture-driven stubs and one
        // assert — `(0 + 4)` should fire the smell on its own.
        let mut t = make_test("a::t");
        t.patch_decorator_count = 0;
        t.stubs_count = 4;
        t.assertion_count = 1;
        let hits = derive_test_smells(&t, &MockSmellConfig::default());
        let mo = hits.iter().find(|h| h.category == "mock_overuse").expect("mock_overuse hit");
        assert_eq!(mo.evidence, "4 mocks, 1 assertions");
    }

    #[test]
    fn per_test_mock_overuse_sums_patches_and_stubs() {
        // 2 patches + 2 stubs = 4 against 1 assert.
        let mut t = make_test("a::t");
        t.patch_decorator_count = 2;
        t.stubs_count = 2;
        t.assertion_count = 1;
        let hits = derive_test_smells(&t, &MockSmellConfig::default());
        let mo = hits.iter().find(|h| h.category == "mock_overuse").expect("mock_overuse hit");
        assert_eq!(mo.evidence, "4 mocks, 1 assertions");
    }

    #[test]
    fn per_test_mock_overuse_consumes_mock_construction_count() {
        // Three body-level `Mock()` constructions, one assert, nothing else:
        // the per-test sum matches the file-scope one.
        let mut t = make_test("a::t");
        t.mock_construction_count = 3;
        t.assertion_count = 1;
        let hits = derive_test_smells(&t, &MockSmellConfig::default());
        let mo = hits.iter().find(|h| h.category == "mock_overuse").expect("mock_overuse hit");
        assert_eq!(mo.evidence, "3 mocks, 1 assertions");
    }

    #[test]
    fn helper_assertions_count_against_mock_overuse() {
        // Three mocks verified by three `assert_frame_equal` calls is the
        // same balance as three mocks and three `assert`s: no smell.
        let mut t = make_test("a::t");
        t.mock_construction_count = 3;
        t.helper_assertion_count = 3;
        assert!(derive_test_smells(&t, &MockSmellConfig::default())
            .iter()
            .all(|h| h.category != "mock_overuse"));
        // And the evidence names every assertion it weighed.
        t.mock_construction_count = 5;
        t.assertion_count = 1;
        t.helper_assertion_count = 1;
        let hits = derive_test_smells(&t, &MockSmellConfig::default());
        let mo = hits.iter().find(|h| h.category == "mock_overuse").expect("mock_overuse hit");
        assert_eq!(mo.evidence, "5 mocks, 2 assertions");
    }

    #[test]
    fn file_scope_counts_helper_assertions_too() {
        let mut f = make_file("a");
        f.mock_construction_count = 3;
        f.assertion_count = 0;
        let mut t = make_test("a::t");
        t.helper_assertion_count = 3;
        let refs = vec![&t];
        let hits = derive_file_smells(&f, &refs, &MockSmellConfig::default());
        assert!(hits.iter().all(|h| h.category != "mock_overuse"), "{hits:?}");
    }

    #[test]
    fn helper_verified_test_breaks_file_level_mock_only() {
        // One test asserts only on the mock, the other verifies through a
        // helper: not every verifying test in the file is mock-only.
        let f = make_file("a");
        let mut mock_only = make_test("a::m");
        mock_only.assertion_count = 1;
        mock_only.only_asserts_on_mock = true;
        let mut helped = make_test("a::h");
        helped.helper_assertion_count = 1;
        let refs = vec![&mock_only, &helped];
        let hits = derive_file_smells(&f, &refs, &MockSmellConfig::default());
        assert!(hits.iter().all(|h| h.category != "mock_only_assertions"), "{hits:?}");
    }

    #[test]
    fn per_test_mock_overuse_ignores_patch_call_count() {
        // `patch_call_count` re-counts sites already in the construction and
        // stub counts; adding it to the sum would count them twice.
        let mut t = make_test("a::t");
        t.patch_call_count = 10;
        t.assertion_count = 1;
        let hits = derive_test_smells(&t, &MockSmellConfig::default());
        assert!(hits.iter().all(|h| h.category != "mock_overuse"), "{hits:?}");
    }

    #[test]
    fn file_level_mock_overuse_includes_stubs_count() {
        // No constructions / no decorators, but a stub-heavy file with one
        // assert — `(0 + 0 + 5)` fires `mock_overuse` at file scope.
        let mut f = make_file("a");
        f.mock_construction_count = 0;
        f.patch_decorator_count = 0;
        f.stubs_count = 5;
        f.assertion_count = 1;
        let refs: Vec<&TestRecord> = Vec::new();
        let hits = derive_file_smells(&f, &refs, &MockSmellConfig::default());
        let mo = hits.iter().find(|h| h.category == "mock_overuse").expect("mock_overuse hit");
        assert_eq!(mo.evidence, "5 mocks, 1 assertions");
    }
}
