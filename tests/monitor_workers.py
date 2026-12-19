"""Reap detached monitor children even in Linux containers without an init."""

import ctypes
import os
import sys


def adopt_workers(test):
    """Temporarily adopt orphaned descendants until this test's cleanup."""
    if sys.platform != "linux" or not hasattr(os, "P_PIDFD"):
        return
    # Keep the previous setting intact in a runner that already reaps.
    pr_set_child_subreaper, pr_get_child_subreaper = 36, 37
    prctl = ctypes.CDLL(None).prctl
    old = ctypes.c_int()
    if prctl(pr_get_child_subreaper, ctypes.byref(old), 0, 0, 0) == 0 and not old.value:
        if prctl(pr_set_child_subreaper, 1, 0, 0, 0) == 0:
            test.addCleanup(prctl, pr_set_child_subreaper, 0, 0, 0, 0)


def reap_worker(fd):
    """Collect just this exited process. Never wait on unrelated children."""
    if hasattr(os, "P_PIDFD"):
        try:
            os.waitid(os.P_PIDFD, fd, os.WEXITED | os.WNOHANG)
        except ChildProcessError:
            # Some kernels restrict subreapers. The system init owns it.
            pass
