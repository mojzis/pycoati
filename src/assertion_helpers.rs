//! Assertion-helper name sets.
//!
//! Plenty of tests verify through a call rather than an `assert` keyword:
//!
//! ```python
//! pandas.testing.assert_frame_equal(result, expected)
//! with pytest.warns(DeprecationWarning):
//!     old_api()
//! ```
//!
//! Such a test fails when the helper raises, so counting it as assertionless
//! is wrong. The parser records each such site in
//! [`crate::TestRecord::helper_assertion_count`], kept apart from the
//! syntactic `assertion_count` the way `external_verification_count` is.
//!
//! Three sources, all deliberately closed:
//!
//! * **known library helpers**, listed here and matched against call heads
//!   *canonicalized* through the file's import map — so
//!   `import numpy as np; np.testing.assert_allclose(...)` and
//!   `from pandas.testing import assert_frame_equal` both resolve;
//! * **guarded raises** — `raise AssertionError` under a condition, which is
//!   an `assert` spelled out. Not a call, but the same kind of site as
//!   `pytest.fail` under an `if`, so it is counted with the helpers. The
//!   parser credits one only when it is conditional and its failure can
//!   reach pytest;
//! * **same-file helpers** — a module-level function, or a method of the
//!   test's own class, whose body holds a non-mock effective assertion. The
//!   parser follows one level of indirection and no further: no imports, no
//!   `conftest.py`, no helper-calls-helper chains. A helper whose only
//!   assertions target the Mock API is not counted, which under-credits
//!   verification — the safe direction.
//!
//! Like [`crate::mock_api`] and [`crate::verification`], this module is the
//! single source of truth for the literal names.

/// Library modules whose `assert_*` functions raise `AssertionError` on a
/// mismatch. Matched as `<module>.assert_<anything>`, one segment deep.
pub const ASSERTION_HELPER_MODULES: &[&str] =
    &["numpy.testing", "pandas.testing", "polars.testing"];

/// Prefix a function in an [`ASSERTION_HELPER_MODULES`] module must carry to
/// be an assertion: `assert_frame_equal` is, `makeDataFrame` is not.
const ASSERTION_HELPER_PREFIX: &str = "assert_";

/// Canonical calls that fail the test outright when reached.
pub const FAILING_CALLS: &[&str] = &["pytest.fail"];

/// Canonical context managers that fail the test unless their block does
/// something specific — the warning-shaped siblings of `pytest.raises`,
/// counted per `with` block in the same way.
pub const CHECKING_CONTEXT_MANAGERS: &[&str] = &["pytest.warns", "pytest.deprecated_call"];

/// The exception a guarded `raise` must name to count as verification:
/// `if actual != expected: raise AssertionError(...)` is an `assert` written
/// out by hand. Only the built-in is recognised — a subclass or any other
/// exception type is not, whatever it is called.
pub const FAILING_EXCEPTION: &str = "AssertionError";

/// Exception classes an `except` clause can name to catch a
/// [`FAILING_EXCEPTION`]: the class itself and its two built-in bases.
pub const ASSERTION_CATCHING_EXCEPTIONS: &[&str] =
    &[FAILING_EXCEPTION, "Exception", "BaseException"];

/// The module the built-in exceptions can be spelled through.
const BUILTINS_PREFIX: &str = "builtins.";

/// True iff a canonical name is the built-in `AssertionError`, bare or as
/// `builtins.AssertionError`.
pub fn is_failing_exception(canonical: &str) -> bool {
    without_builtins_prefix(canonical) == FAILING_EXCEPTION
}

/// `builtins.X` → `X`; anything else unchanged.
fn without_builtins_prefix(canonical: &str) -> &str {
    canonical.strip_prefix(BUILTINS_PREFIX).unwrap_or(canonical)
}

/// True iff an `except` clause naming `canonical` catches an
/// `AssertionError`.
pub fn catches_failing_exception(canonical: &str) -> bool {
    ASSERTION_CATCHING_EXCEPTIONS.contains(&without_builtins_prefix(canonical))
}

/// True iff a canonical call-head is a library assertion helper or a
/// failing call: `numpy.testing.assert_allclose`, `pytest.fail`.
pub fn is_library_assertion_call(canonical: &str) -> bool {
    FAILING_CALLS.contains(&canonical)
        || ASSERTION_HELPER_MODULES.iter().any(|module| {
            canonical.strip_prefix(module).and_then(|rest| rest.strip_prefix('.')).is_some_and(
                |name| name.starts_with(ASSERTION_HELPER_PREFIX) && !name.contains('.'),
            )
        })
}

/// True iff a canonical call-head is a checking context manager:
/// `pytest.warns`, `pytest.deprecated_call`.
pub fn is_checking_context_manager(canonical: &str) -> bool {
    CHECKING_CONTEXT_MANAGERS.contains(&canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_helpers_match_under_their_modules() {
        for c in [
            "numpy.testing.assert_allclose",
            "numpy.testing.assert_array_equal",
            "pandas.testing.assert_frame_equal",
            "polars.testing.assert_series_equal",
            "pytest.fail",
        ] {
            assert!(is_library_assertion_call(c), "{c}");
        }
        for c in [
            "assert_frame_equal",
            "numpy.allclose",
            "pandas.testing.makeDataFrame",
            "myproj.testing.assert_ok",
            "numpy.testingx.assert_allclose",
            "numpy.testing.assert_allclose.inner",
            "pytest.raises",
        ] {
            assert!(!is_library_assertion_call(c), "{c}");
        }
    }

    #[test]
    fn only_the_builtin_assertion_error_is_a_failing_exception() {
        assert!(is_failing_exception("AssertionError"));
        assert!(is_failing_exception("builtins.AssertionError"));
        assert!(!is_failing_exception("ValueError"));
        assert!(!is_failing_exception("myproj.AssertionError"));
        assert!(!is_failing_exception("MyAssertionError"));
    }

    #[test]
    fn assertion_error_is_caught_by_itself_and_its_bases() {
        for c in ["AssertionError", "Exception", "BaseException", "builtins.Exception"] {
            assert!(catches_failing_exception(c), "{c}");
        }
        for c in ["ValueError", "TypeError", "myproj.Exception"] {
            assert!(!catches_failing_exception(c), "{c}");
        }
    }

    #[test]
    fn checking_context_managers_match_exactly() {
        assert!(is_checking_context_manager("pytest.warns"));
        assert!(is_checking_context_manager("pytest.deprecated_call"));
        assert!(!is_checking_context_manager("warns"), "canonicalized first");
        assert!(!is_checking_context_manager("pytest.raises"), "counted as an assertion");
    }
}
