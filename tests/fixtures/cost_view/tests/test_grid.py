# The cost-view fixture (issue #58): a 4 x 4 x 4 grid whose cases each pay a
# function-scoped fixture's setup to check a pure rule, next to one test
# whose single call is slower than any one grid case but cheaper than all 64.
import time

import pytest

SIZES = [1, 2, 3, 4]


@pytest.mark.database
@pytest.mark.parametrize("a", SIZES)
@pytest.mark.parametrize("b", [1, 2, 3, 4])
@pytest.mark.parametrize("c", (1, 2, 3, 4))
def test_rule_through_db(seeded_db, a, b, c):
    assert a * b * c > 0


def test_slow_call():
    time.sleep(0.3)
    assert True


@pytest.mark.parametrize("x", [i for i in range(3)])
def test_non_literal_grid(x):
    assert x >= 0
