//! Suspicion scoring (Run 3 step 10).
//!
//! Per-test score blends five heuristic signals — mock-only assertions,
//! patch density, setup-to-assertion ratio, zero-assert tests, and
//! smell density — each weighted by a tunable constant. File-level scores are
//! the mean of their tests' scores plus a small mock-overuse bonus.
//!
//! Weights, sub-metric definitions, and the bonus shape are documented in
//! `WEIGHTS.md` at the repo root; the in-code [`DEFAULT`] constant is the
//! single source of truth at runtime. Run 3 ships static defaults — there is
//! no TOML loader or `--weights` flag (planned v2 extension; see
//! `WEIGHTS.md`).

use crate::{FileRecord, TestRecord};

/// Weights for the per-test suspicion-score formula.
///
/// Lives in the crate-private `suspicion` module. v1 ships with [`DEFAULT`]
/// and no runtime override — exposing this surface is a deliberate next-step
/// design decision (see `WEIGHTS.md`).
///
/// Field names mirror the formula in `WEIGHTS.md` exactly (`w_mock_only`,
/// `w_patch_count`, …); clippy's `struct_field_names` warning is allowed
/// here so the names stay in sync with the docs.
#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_field_names)]
pub struct SuspicionWeights {
    /// Bonus when every assertion in the test targets the Mock API.
    pub w_mock_only: f64,
    /// Density term over patch decorators (saturates at five).
    pub w_patch_count: f64,
    /// Sigmoid term over `setup_to_assertion_ratio` (inflection at 8 lines).
    pub w_setup_ratio: f64,
    /// Bonus when the test has zero `assert_statement` nodes **and** no
    /// external-verification evidence.
    pub w_zero_asserts: f64,
    /// Density term over `smell_hits.len()` (saturates at
    /// [`SMELL_DENSITY_SATURATION`], the per-test category count).
    pub w_smell_density: f64,
}

/// Inflection point of the setup-ratio sigmoid, in source lines per assertion.
///
/// At this ratio the setup term contributes exactly half its weight. It is
/// also what [`crate::accept::Signal::HighSetupRatio`] fires at and what the
/// analyze guide documents as the `setup-heavy` threshold — one number, so
/// retuning the score cannot silently desynchronize the acceptances recorded
/// against it.
pub const SETUP_RATIO_INFLECTION: f64 = 8.0;

/// Scale of the setup-ratio sigmoid: the ratio delta that moves the term one
/// logistic unit.
pub const SETUP_RATIO_SCALE: f64 = 4.0;

/// Locked v1 weights. See `WEIGHTS.md` for rationale and revision policy.
pub const DEFAULT: SuspicionWeights = SuspicionWeights {
    w_mock_only: 0.35,
    w_patch_count: 0.20,
    w_setup_ratio: 0.15,
    w_zero_asserts: 0.20,
    w_smell_density: 0.10,
};

/// Smell count at which the smell-density term reaches its full weight:
/// the number of distinct per-test smell categories, so a test that trips
/// every one saturates the term.
const SMELL_DENSITY_SATURATION: f64 = crate::smells::PER_TEST_SMELL_CATEGORIES.len() as f64;

/// Score one [`TestRecord`] against the weighted formula.
///
/// The formula (verbatim from `WEIGHTS.md`):
///
/// ```text
/// score = w_mock_only     * (only_asserts_on_mock ? 1.0 : 0.0)
///       + w_patch_count   * min((patch_decorator_count + patch_call_count) / 5.0, 1.0)
///       + w_setup_ratio   * sigmoid((setup_to_assertion_ratio - SETUP_RATIO_INFLECTION)
///                                     / SETUP_RATIO_SCALE)
///       + w_zero_asserts  * (unverified ? 1.0 : 0.0)
///       + w_smell_density * min(smell_hits.len() / SMELL_DENSITY_SATURATION, 1.0)
///
/// unverified = assertion_count == 0 && external_verification_count == 0
///              && helper_assertion_count == 0
///              (`TestRecord::verifies_nothing`)
/// ```
///
/// The zero-assert term asks whether the test can fail for its own reason,
/// not whether an `assert` keyword appears in it. A test that checks a
/// child process's exit status (`external_verification_count > 0`) fails
/// when that child fails, so the term does not apply — and its mock, patch
/// and smell terms score as they would for any other test.
///
/// The `setup_to_assertion_ratio` this function reads is itself computed
/// differently for such a test — measured to the verification call site
/// rather than to the end of the body, see
/// `parser::compute_setup_to_assertion_ratio` — so the setup term is not
/// suppressed here, just no longer fed the whole body height.
pub fn score_test(test: &TestRecord, weights: &SuspicionWeights) -> f64 {
    let mock_only_term = if test.only_asserts_on_mock { weights.w_mock_only } else { 0.0 };

    let patches = test.patch_decorator_count.saturating_add(test.patch_call_count);
    let patch_ratio = (patches as f64 / 5.0).min(1.0);
    let patch_term = weights.w_patch_count * patch_ratio;

    let setup_term = weights.w_setup_ratio
        * sigmoid((test.setup_to_assertion_ratio - SETUP_RATIO_INFLECTION) / SETUP_RATIO_SCALE);

    let zero_asserts_term = if test.verifies_nothing() { weights.w_zero_asserts } else { 0.0 };

    let smell_ratio = (test.smell_hits.len() as f64 / SMELL_DENSITY_SATURATION).min(1.0);
    let smell_term = weights.w_smell_density * smell_ratio;

    mock_only_term + patch_term + setup_term + zero_asserts_term + smell_term
}

/// Score one [`FileRecord`] from its tests' already-computed scores.
///
/// File score = `mean(test_scores) + bonus`, where the bonus grows linearly
/// once `mock_construction_count / max(assertion_count, 1) > 1.0` and is
/// capped at `0.1`. Empty `test_scores` returns `0.0` without panicking.
pub fn score_file(file: &FileRecord, test_scores: &[f64]) -> f64 {
    if test_scores.is_empty() {
        return 0.0;
    }
    let mean = test_scores.iter().copied().sum::<f64>() / test_scores.len() as f64;
    let denom = file.assertion_count.max(1) as f64;
    let ratio = file.mock_construction_count as f64 / denom;
    let raw_bonus = (ratio - 1.0).max(0.0) * 0.05;
    let bonus = raw_bonus.min(0.1);
    mean + bonus
}

/// Return the top-N test nodeids by suspicion score (descending), tie-broken
/// by nodeid ascending for determinism. `n = 0` returns an empty vector;
/// `n` above the record count returns every nodeid.
///
/// Takes an iterator rather than a slice so callers can rank a subset —
/// `lib.rs` filters out tests whose every active signal was accepted before
/// handing the rest over.
pub fn top_n_tests<'a>(records: impl IntoIterator<Item = &'a TestRecord>, n: usize) -> Vec<String> {
    let mut ranked: Vec<(&str, f64)> =
        records.into_iter().map(|t| (t.nodeid.as_str(), t.suspicion_score)).collect();
    if n == 0 || ranked.is_empty() {
        return Vec::new();
    }
    // `total_cmp` is a total order over f64 (NaN-aware), so the sort is
    // panic-free and deterministic even if a NaN somehow slips in.
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    ranked.into_iter().take(n).map(|(nodeid, _)| nodeid.to_string()).collect()
}

/// Return the top-N file paths by file score (descending), tie-broken by
/// path ascending. `files` and `scores` must align by index; mismatched
/// lengths yield an empty vector.
pub fn top_n_files(files: &[FileRecord], scores: &[f64], n: usize) -> Vec<String> {
    if n == 0 || files.is_empty() || files.len() != scores.len() {
        return Vec::new();
    }
    let mut ranked: Vec<(String, f64)> = files
        .iter()
        .zip(scores.iter().copied())
        .map(|(f, s)| (f.path.display().to_string(), s))
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.into_iter().take(n).map(|(path, _)| path).collect()
}

/// Logistic sigmoid: `1 / (1 + e^-x)`. Centered at `x = 0` with value `0.5`,
/// saturating to `0` and `1` for large negative / positive inputs.
fn sigmoid(x: f64) -> f64 {
    1.0 / (1.0 + (-x).exp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SmellHit;
    use std::path::PathBuf;

    fn make_test(nodeid: &str) -> TestRecord {
        TestRecord {
            nodeid: nodeid.to_string(),
            file: PathBuf::from("tests/test_x.py"),
            line: 1,
            assertion_count: 1,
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

    fn smell_hit() -> SmellHit {
        SmellHit {
            category: "mock_overuse".to_string(),
            test: None,
            line: 0,
            evidence: String::new(),
        }
    }

    /// Supremum of the per-test score over records the parser can emit.
    /// `w_mock_only` and `w_zero_asserts` are mutually exclusive (the first
    /// needs an assertion, the second none), so the ceiling is the
    /// mock-only branch with every other term at full weight.
    const REACHABLE_CEILING: f64 = DEFAULT.w_mock_only
        + DEFAULT.w_patch_count
        + DEFAULT.w_setup_ratio
        + DEFAULT.w_smell_density;

    fn approx_eq(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn mock_only_term_is_w_mock_only_when_true() {
        let mut t = make_test("a");
        t.only_asserts_on_mock = true;
        // setup_to_assertion_ratio defaults to 0 — sigmoid((0-8)/4) = sigmoid(-2),
        // a small positive constant. We isolate the mock-only term by checking
        // it appears alone among the on/off flags.
        let on = score_test(&t, &DEFAULT);
        t.only_asserts_on_mock = false;
        let off = score_test(&t, &DEFAULT);
        assert!(approx_eq(on - off, DEFAULT.w_mock_only));
    }

    #[test]
    fn mock_only_term_is_zero_when_false() {
        let mut t = make_test("a");
        t.only_asserts_on_mock = false;
        // The score should not depend on w_mock_only when the flag is off.
        let mut weights = DEFAULT;
        let s1 = score_test(&t, &weights);
        weights.w_mock_only = 999.0;
        let s2 = score_test(&t, &weights);
        assert!(approx_eq(s1, s2));
        // Sanity: also confirm sweeping the other terms still works.
        t.only_asserts_on_mock = false;
        let _ = score_test(&t, &weights);
    }

    #[test]
    fn patch_count_term_clamps_at_five() {
        let mut a = make_test("a");
        a.patch_decorator_count = 5;
        let mut b = make_test("b");
        b.patch_decorator_count = 10;
        let sa = score_test(&a, &DEFAULT);
        let sb = score_test(&b, &DEFAULT);
        assert!(approx_eq(sa, sb), "patch_count term must saturate at 5: {sa} vs {sb}");
    }

    #[test]
    fn zero_asserts_term_is_off_when_a_helper_verifies() {
        let mut t = make_test("a");
        t.assertion_count = 0;
        t.helper_assertion_count = 1;
        let verified = score_test(&t, &DEFAULT);
        t.helper_assertion_count = 0;
        let unverified = score_test(&t, &DEFAULT);
        assert!(approx_eq(unverified - verified, DEFAULT.w_zero_asserts));
    }

    #[test]
    fn patch_calls_score_like_patch_decorators() {
        // A `with patch(...)` / `mocker.patch(...)` contributes exactly what
        // a `@patch` decorator does, and the two add up toward saturation.
        let mut decorated = make_test("a");
        decorated.patch_decorator_count = 2;
        let mut called = make_test("b");
        called.patch_call_count = 2;
        let mut mixed = make_test("c");
        mixed.patch_decorator_count = 1;
        mixed.patch_call_count = 1;
        let sd = score_test(&decorated, &DEFAULT);
        assert!(approx_eq(sd, score_test(&called, &DEFAULT)));
        assert!(approx_eq(sd, score_test(&mixed, &DEFAULT)));
        let mut none = make_test("d");
        none.patch_decorator_count = 0;
        assert!(approx_eq(sd - score_test(&none, &DEFAULT), DEFAULT.w_patch_count * 2.0 / 5.0));

        let mut saturated = make_test("e");
        saturated.patch_decorator_count = 3;
        saturated.patch_call_count = 7;
        let mut five = make_test("f");
        five.patch_decorator_count = 5;
        assert!(approx_eq(score_test(&saturated, &DEFAULT), score_test(&five, &DEFAULT)));
    }

    #[test]
    fn setup_ratio_term_inflection_at_eight() {
        let mut t = make_test("a");
        t.setup_to_assertion_ratio = 8.0;
        // Score at ratio = 8 with w_setup_ratio contributing exactly 0.5 *
        // w_setup_ratio. Isolate by zeroing every other term:
        t.only_asserts_on_mock = false;
        t.patch_decorator_count = 0;
        t.assertion_count = 1; // non-zero → zero-asserts term off
        t.smell_hits.clear();
        let s = score_test(&t, &DEFAULT);
        assert!(
            approx_eq(s, 0.5 * DEFAULT.w_setup_ratio),
            "expected exactly 0.5 * w_setup_ratio at inflection, got {s}"
        );
    }

    #[test]
    fn setup_ratio_term_saturates_high_low() {
        let mut t = make_test("a");
        t.assertion_count = 1;
        t.setup_to_assertion_ratio = 0.0;
        let low = score_test(&t, &DEFAULT);
        t.setup_to_assertion_ratio = 30.0;
        let high = score_test(&t, &DEFAULT);
        // Low should be a small fraction of w_setup_ratio; high should approach
        // w_setup_ratio. Both must stay bounded inside [0, w_setup_ratio].
        assert!((0.0..0.05).contains(&low));
        assert!(high > 0.95 * DEFAULT.w_setup_ratio && high <= DEFAULT.w_setup_ratio + 1e-12);
    }

    #[test]
    fn zero_asserts_term_fires_only_when_zero() {
        let mut t = make_test("a");
        t.assertion_count = 0;
        let zero = score_test(&t, &DEFAULT);
        t.assertion_count = 1;
        let one = score_test(&t, &DEFAULT);
        assert!(approx_eq(zero - one, DEFAULT.w_zero_asserts));
    }

    #[test]
    fn zero_asserts_term_is_off_when_external_verification_exists() {
        let mut t = make_test("a");
        t.assertion_count = 0;
        t.external_verification_count = 1;
        let verified = score_test(&t, &DEFAULT);
        t.external_verification_count = 0;
        let unverified = score_test(&t, &DEFAULT);
        assert!(approx_eq(unverified - verified, DEFAULT.w_zero_asserts));
    }

    #[test]
    fn external_verification_suppresses_only_the_zero_asserts_term() {
        // Everything else the test trips must still score: recognising the
        // child process is not an exemption from the other heuristics.
        let mut t = make_test("a");
        t.assertion_count = 0;
        t.external_verification_count = 1;
        t.only_asserts_on_mock = true;
        t.patch_decorator_count = 5;
        t.smell_hits = vec![smell_hit(), smell_hit(), smell_hit()];
        t.setup_to_assertion_ratio = 8.0;
        let s = score_test(&t, &DEFAULT);
        // 0.35 + 0.20 + 0.075 + 0.00 + 0.10 = 0.725
        assert!(approx_eq(s, 0.725), "expected 0.725, got {s}");
    }

    /// Only two per-test smell categories exist, so a saturation point of
    /// three left a third of `w_smell_density` unreachable. The term must
    /// saturate at the category count: both smells give the full weight.
    #[test]
    fn smell_density_saturates_at_the_per_test_category_count() {
        let mut none = make_test("a");
        none.smell_hits.clear();
        let mut one = make_test("b");
        one.smell_hits = vec![smell_hit()];
        let mut both = make_test("c");
        both.smell_hits = vec![smell_hit(), smell_hit()];
        let mut ten = make_test("d");
        ten.smell_hits = (0..10).map(|_| smell_hit()).collect();
        let s0 = score_test(&none, &DEFAULT);
        assert!(approx_eq(score_test(&one, &DEFAULT) - s0, DEFAULT.w_smell_density / 2.0));
        assert!(approx_eq(score_test(&both, &DEFAULT) - s0, DEFAULT.w_smell_density));
        assert!(approx_eq(score_test(&ten, &DEFAULT), score_test(&both, &DEFAULT)));
    }

    /// The highest score a test can actually reach: mock-only (which needs
    /// an assertion, so the zero-assert term is off), saturated patches,
    /// both smells, and a setup ratio far past the inflection. The setup
    /// sigmoid never reaches 1, so the bound is approached, not attained.
    #[test]
    fn reachable_ceiling_is_mock_only_branch() {
        let mut t = make_test("a");
        t.only_asserts_on_mock = true;
        t.assertion_count = 1;
        t.mock_assertion_count = 1;
        t.patch_decorator_count = 5;
        t.smell_hits = vec![smell_hit(), smell_hit()];
        t.setup_to_assertion_ratio = 100.0;
        let s = score_test(&t, &DEFAULT);
        assert!(s < REACHABLE_CEILING, "{s}");
        assert!(REACHABLE_CEILING - s < 1e-9, "{s}");
        assert!(approx_eq(REACHABLE_CEILING, 0.80));

        // The unverified branch tops out lower: no mock-only term, and
        // only `mock_overuse` can fire on an assertionless test.
        let mut u = make_test("b");
        u.assertion_count = 0;
        u.patch_decorator_count = 5;
        u.smell_hits = vec![smell_hit()];
        u.setup_to_assertion_ratio = 100.0;
        let su = score_test(&u, &DEFAULT);
        assert!(su < 0.60 && 0.60 - su < 1e-9, "{su}");
    }

    #[test]
    fn score_test_sums_all_terms() {
        // Build a test with known values for every term.
        // - only_asserts_on_mock = true  → mock_only contributes 0.35
        // - patch_decorator_count = 3    → patch contributes 0.20 * 3/5 = 0.12
        // - setup_to_assertion_ratio = 8 → setup contributes 0.15 * 0.5 = 0.075
        // - assertion_count = 0          → zero_asserts contributes 0.20
        //   (since asserts == 0, zero_asserts_term fires)
        // - smell_hits.len() = 3         → smell contributes 0.10 * 1.0 = 0.10
        // Sum: 0.35 + 0.12 + 0.075 + 0.20 + 0.10 = 0.845
        let mut t = make_test("a");
        t.only_asserts_on_mock = true;
        t.patch_decorator_count = 3;
        t.setup_to_assertion_ratio = 8.0;
        t.assertion_count = 0;
        t.smell_hits = vec![smell_hit(), smell_hit(), smell_hit()];
        let s = score_test(&t, &DEFAULT);
        assert!(approx_eq(s, 0.845), "expected 0.845, got {s}");
    }

    #[test]
    fn score_file_is_mean_when_no_mock_bonus() {
        let f = make_file("tests/test_x.py");
        // No mock constructions → bonus = 0.
        let scores = [0.1_f64, 0.2, 0.3];
        let s = score_file(&f, &scores);
        assert!(approx_eq(s, 0.2));
    }

    #[test]
    fn score_file_bonus_capped_at_zero_point_one() {
        let mut f = make_file("tests/test_x.py");
        f.mock_construction_count = 100;
        f.assertion_count = 1;
        // ratio = 100, raw_bonus = (100 - 1) * 0.05 = 4.95, capped at 0.1.
        let scores = [0.2_f64];
        let s = score_file(&f, &scores);
        assert!(approx_eq(s, 0.3), "expected mean (0.2) + cap (0.1) = 0.3, got {s}");
    }

    #[test]
    fn score_file_bonus_zero_when_ratio_le_one() {
        let mut f = make_file("tests/test_x.py");
        f.mock_construction_count = 1;
        f.assertion_count = 1;
        let scores = [0.5_f64];
        let s = score_file(&f, &scores);
        assert!(approx_eq(s, 0.5), "expected mean (0.5) + bonus (0) = 0.5, got {s}");
    }

    #[test]
    fn score_file_empty_tests_returns_zero() {
        let f = make_file("tests/test_x.py");
        let s = score_file(&f, &[]);
        assert!(approx_eq(s, 0.0));
    }

    #[test]
    fn top_n_tests_sorted_desc_by_score_then_asc_by_nodeid() {
        let mut a = make_test("a");
        a.suspicion_score = 0.1;
        let mut b = make_test("b");
        b.suspicion_score = 0.1;
        let mut c = make_test("c");
        c.suspicion_score = 0.5;
        let records = vec![a, b, c];
        let top = top_n_tests(&records, 3);
        assert_eq!(top, vec!["c".to_string(), "a".to_string(), "b".to_string()]);
    }

    #[test]
    fn top_n_tests_caps_at_n() {
        let records: Vec<TestRecord> = (0..30)
            .map(|i| {
                let mut t = make_test(&format!("t{i:02}"));
                t.suspicion_score = f64::from(i) / 100.0;
                t
            })
            .collect();
        let top = top_n_tests(&records, 5);
        assert_eq!(top.len(), 5);
    }

    #[test]
    fn top_n_tests_n_zero_returns_empty() {
        let a = make_test("a");
        let top = top_n_tests(&[a], 0);
        assert!(top.is_empty());
    }

    #[test]
    fn top_n_files_sorted_desc_then_asc_by_path() {
        let f_a = make_file("a");
        let f_b = make_file("b");
        let f_c = make_file("c");
        let files = vec![f_a, f_b, f_c];
        let scores = vec![0.1, 0.1, 0.5];
        let top = top_n_files(&files, &scores, 3);
        assert_eq!(top, vec!["c".to_string(), "a".to_string(), "b".to_string()]);
    }

    #[test]
    fn top_n_files_caps_at_n() {
        let files: Vec<FileRecord> = (0..30).map(|i| make_file(&format!("f{i:02}"))).collect();
        let scores: Vec<f64> = (0..30).map(|i| f64::from(i) / 100.0).collect();
        let top = top_n_files(&files, &scores, 5);
        assert_eq!(top.len(), 5);
    }
}
