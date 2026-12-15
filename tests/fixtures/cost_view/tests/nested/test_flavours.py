# Requests a `params=` fixture from the conftest one directory up: the
# static case count must be unknown, not 1.


def test_flavoured(flavour):
    assert flavour
