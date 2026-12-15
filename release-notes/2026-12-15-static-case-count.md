---
kind: added
---

Each test function reports `static_case_count`, the number of cases its `parametrize` marks generate, counted from the source; it is `null` when the cases are not written out literally. With `--static-only`, the "Top costly functions" section in `--format pretty` ranks functions by this count.
