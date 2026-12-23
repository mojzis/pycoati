"""pytest plugin behind `pycoati --fixture-timing`.

pycoati writes this file to a temporary directory and loads it with `-p` for
its durations run. It times every fixture setup and writes one JSON report
per process (pytest-xdist runs several) into $PYCOATI_FIXTURE_TIMING_DIR.
"""

import inspect
import json
import os
import time

import pytest


class _Recorder:
    def __init__(self):
        # Held from import on, on an instance: tests change directory and
        # environment, and clock-freezing libraries patch module globals.
        self.clock = time.perf_counter
        self.out_dir = os.environ["PYCOATI_FIXTURE_TIMING_DIR"]
        self.root = os.path.realpath(os.getcwd())
        self.records = {}
        # Seconds spent in nested setups, one entry per setup in progress.
        self.nested = []

    def record(self, fixturedef):
        """The record of `fixturedef`, or None if it is not a fixture."""
        func = inspect.unwrap(fixturedef.func)
        # pytest 8+ models each `parametrize` argument as a fixture. The name is
        # private to pytest; tests/fixture_timing.rs fails if it changes.
        if getattr(func, "__name__", "") == "get_direct_param_fixture_func":
            return None
        key = (fixturedef.argname, fixturedef.scope, self.location(func))
        return self.records.setdefault(key, {"setups": 0, "seconds": 0.0, "tests": set()})

    def location(self, func):
        """`path:line`, or the module name for an installed package."""
        module = getattr(func, "__module__", None) or ""
        code = getattr(func, "__code__", None)
        if code is None:
            return module
        path = os.path.realpath(os.path.join(self.root, code.co_filename))
        parts = path.split(os.sep)
        if "site-packages" in parts or "dist-packages" in parts:
            return module
        if path.startswith(os.path.join(self.root, "")):
            path = os.path.relpath(path, self.root)
        return "{}:{}".format(path.replace(os.sep, "/"), code.co_firstlineno)

    def requested(self, item):
        """The fixtures `item` requests by argument, mark or autouse."""
        info = getattr(item, "_fixtureinfo", None)
        for name, defs in getattr(info, "name2fixturedefs", {}).items():
            # The last definition wins; it uses the one before it only if it
            # requests its own name.
            for fixturedef in reversed(defs):
                yield fixturedef
                if name not in fixturedef.argnames:
                    break

    def add_test(self, fixturedef, item):
        record = self.record(fixturedef)
        if record is not None and item is not None:
            record["tests"].add(item.nodeid)


_recorder = _Recorder()


# Not reached for a test skipped by a mark: it requests nothing.
def pytest_runtest_setup(item):
    for fixturedef in _recorder.requested(item):
        _recorder.add_test(fixturedef, item)


@pytest.hookimpl(hookwrapper=True, tryfirst=True)
def pytest_fixture_setup(fixturedef, request):
    nested = _recorder.nested
    nested.append(0.0)
    start = _recorder.clock()
    yield
    elapsed = _recorder.clock() - start
    own = elapsed - nested.pop()
    if nested:
        nested[-1] += elapsed
    record = _recorder.record(fixturedef)
    if record is not None:
        record["setups"] += 1
        record["seconds"] += own
    # Catches `request.getfixturevalue`, which no signature shows.
    _recorder.add_test(fixturedef, getattr(request, "_pyfuncitem", None))


def pytest_sessionfinish():
    report = [
        {
            "name": name,
            "scope": scope,
            "defined_at": location,
            "setup_count": record["setups"],
            "total_seconds": record["seconds"],
            "test_count": len(record["tests"]),
        }
        for (name, scope, location), record in _recorder.records.items()
        if record["setups"]
    ]
    path = os.path.join(_recorder.out_dir, "{}.json".format(os.getpid()))
    with open(path, "w", encoding="utf-8") as f:
        json.dump(report, f)
