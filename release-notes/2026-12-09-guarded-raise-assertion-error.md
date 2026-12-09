---
kind: changed
---

A test that checks its result with `if ...: raise AssertionError(...)` used to be reported as having no assertions. `pycoati` now counts that raise in `helper_assertion_count`, the same as `pytest.fail`, unless the raise is unconditional or the test catches the error itself.
