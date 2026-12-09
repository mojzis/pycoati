---
kind: fixed
---

`assertion_count` counts a `pytest.raises` block when it is not the first item of its `with` statement, and when `pytest` or `raises` is imported under another name (`import pytest as pt`, `from pytest import raises as expect_error`). Such tests no longer get flagged with `zero_asserts`.
