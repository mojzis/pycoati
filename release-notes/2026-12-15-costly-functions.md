---
kind: added
---

`suite.costly_functions` and a "Top costly functions" section in `--format pretty` rank test functions by their time summed over all parametrized cases, with setup, call and teardown each in seconds. Parametrized functions that spend nearly all their time in fixture setup and teardown to check something cheap are flagged as fixture-dominated.
