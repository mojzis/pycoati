import time

import pytest


@pytest.fixture
def seeded_db():
    # Stands in for seeding a database: every case pays it in setup.
    time.sleep(0.012)
    return {"rows": 3}
