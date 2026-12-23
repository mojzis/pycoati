import pytest


@pytest.fixture
def settings(settings):
    # Overrides the parent conftest's fixture and builds on it.
    return {**settings, "debug": True}
