---
kind: added
---

Each test function reports `static_case_count`, the number of cases its `parametrize` marks generate, counted from the source. It is `null` when the cases are not written out literally or a fixture with `params=` multiplies them; `--static-only` views list the largest grids and the unknown ones.
