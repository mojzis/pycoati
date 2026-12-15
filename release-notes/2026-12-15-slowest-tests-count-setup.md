---
kind: fixed
---

`suite.slowest_tests` ranks tests by setup, call and teardown time together, and lists each stage separately. It used to count the call alone, so a test that spends its time building fixtures looked fast.
