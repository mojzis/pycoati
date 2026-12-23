import pytest


@pytest.mark.parametrize("a", range(8))
@pytest.mark.parametrize("b", range(8))
def test_grid(seeded_db, a, b):
    assert seeded_db["rows"] + a + b >= 3


def test_client(client):
    assert client == "up"


def test_server(server):
    assert server == "up"


def test_server_on_demand(request):
    assert request.getfixturevalue("server") == "up"


@pytest.mark.skip(reason="never requests its fixture")
def test_skipped(seeded_db):
    assert seeded_db


def test_settings(settings):
    assert settings == {"debug": False}
