import time

import pytest


@pytest.fixture
def seeded_db():
    # Function-scoped: every requesting case pays the 10 ms again.
    time.sleep(0.01)
    return {"rows": 3}


@pytest.fixture(scope="session")
def server():
    # Session-scoped: paid once, however many tests request it.
    time.sleep(0.3)
    return "up"


@pytest.fixture
def client(request):
    # Builds `server` from inside its own body: that time is the server's.
    server = request.getfixturevalue("server")
    time.sleep(0.01)
    return server


@pytest.fixture
def settings():
    return {"debug": False}
