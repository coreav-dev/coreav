"""A test that hangs ends the run with every thread's stack, instead of the
job's time limit ending it without a word. `pytest -v` has printed its name."""

import faulthandler
import os

import pytest

LIMIT = 120  # seconds for one test; a whole run takes less than a minute
STDERR = pytest.StashKey()


def watch(config):
    # Works while the wheel holds the interpreter lock, unlike a thread. It is
    # never cancelled, so it also ends a run that hangs before or after a test.
    faulthandler.dump_traceback_later(LIMIT, exit=True, file=config.stash[STDERR])


def pytest_configure(config):
    # Standard error is captured during a test, so keep the real one.
    config.stash[STDERR] = os.fdopen(os.dup(2), "w")
    watch(config)


@pytest.hookimpl(tryfirst=True)
def pytest_runtest_setup(item):
    watch(item.config)
