"""Tests that verify through helpers instead of `assert` statements.

Every test passes under pytest. The `verified_*` tests can fail for their
own reason; the `unverified_*` tests cannot, despite calling a helper.
"""

import contextlib
import warnings
from unittest.mock import Mock

import pytest


def total(items):
    return sum(items)


def old_total(items):
    warnings.warn("use total()", DeprecationWarning)
    return total(items)


def check_total(items, expected):
    assert total(items) == expected


def check_total_by_raise(items, expected):
    if total(items) != expected:
        raise AssertionError(f"expected {expected}")


def check_was_called(m):
    m.assert_called_once()


def build_items():
    return [1, 2, 3]


def assert_via(items, expected):
    check_total(items, expected)


def test_verified_by_module_helper():
    items = build_items()
    check_total(items, 6)


def test_verified_by_warning_block():
    with pytest.warns(DeprecationWarning):
        old_total([1])


def test_verified_by_deprecated_call():
    with pytest.deprecated_call():
        old_total([1])


def test_verified_by_pytest_fail():
    result = total([2, 2])
    if result != 4:
        pytest.fail(f"expected 4, got {result}")


def test_verified_by_guarded_raise():
    actual = sorted([2, 1])
    if actual != [1, 2]:
        raise AssertionError(f"unexpected order: {actual}")


def test_verified_by_bare_guarded_raise():
    if total([2, 2]) != 4:
        raise AssertionError


def test_verified_by_raise_after_expected_error():
    try:
        total([1, "a"])
        raise AssertionError("total() accepted a string")
    except TypeError:
        pass


def test_verified_by_raise_in_try_else():
    try:
        total([1, "a"])
    except TypeError:
        pass
    else:
        raise AssertionError("total() accepted a string")


def test_verified_by_raising_helper():
    check_total_by_raise(build_items(), 6)


def test_unverified_caught_raise():
    try:
        if total([2, 2]) != 5:
            raise AssertionError("never reaches pytest")
    except AssertionError:
        pass


def test_unverified_raise_caught_by_exception():
    try:
        if total([2, 2]) != 5:
            raise AssertionError("never reaches pytest")
    except (TypeError, Exception):
        pass


def test_unverified_suppressed_raise():
    with contextlib.suppress(AssertionError):
        if total([2, 2]) != 5:
            raise AssertionError("never reaches pytest")


@pytest.mark.xfail(raises=AssertionError, strict=True)
def test_unverified_unconditional_raise():
    total([2, 2])
    raise AssertionError("always fails, whatever total() returns")


def test_unverified_other_exception_type():
    if total([2, 2]) != 4:
        raise ValueError("not an assertion failure")


def test_unverified_raise_in_uncalled_def():
    def never_called():
        if total([2, 2]) != 4:
            raise AssertionError("unreachable")

    total([2, 2])


def test_unverified_mock_only_helper():
    m = Mock()
    m()
    check_was_called(m)


def test_unverified_two_levels_deep():
    assert_via(build_items(), 6)


class TestCart:
    def _check(self, items, expected):
        assert total(items) == expected

    def _items(self):
        return [4, 5]

    def test_verified_by_method_helper(self):
        self._check(self._items(), 9)
