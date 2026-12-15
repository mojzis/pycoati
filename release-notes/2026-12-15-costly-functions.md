---
kind: added
---

The inventory's `suite.costly_functions` and a "Top costly functions" section in `--format pretty` rank test functions by their time summed over all parametrized cases, with case count and setup share. Functions that spend nearly all their time in fixture setup to check something cheap are flagged as setup-dominated.
