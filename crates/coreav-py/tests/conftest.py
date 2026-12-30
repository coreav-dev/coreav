"""A test that hangs ends the run with its name and every thread's stack,
instead of the job's time limit ending it without a word."""

import faulthandler
import os
import threading

import pytest

LIMIT = 120  # seconds for one test; a whole run takes less than a minute
STDERR = pytest.StashKey()


def watch(config):
    # Works while the wheel holds the interpreter lock, unlike a thread. It is
    # never cancelled, so it also ends a run that hangs before or after a test.
    faulthandler.dump_traceback_later(LIMIT + 5, exit=True, file=config.stash[STDERR])


def pytest_configure(config):
    # Standard error is captured during a test, so keep the real one.
    config.stash[STDERR] = os.fdopen(os.dup(2), "w")
    watch(config)


@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_protocol(item):
    message = f"\n{item.nodeid} took over {LIMIT} s"
    name = threading.Timer(LIMIT, print, [message], {"file": item.config.stash[STDERR], "flush": True})
    name.daemon = True
    name.start()
    watch(item.config)
    yield
    name.cancel()
