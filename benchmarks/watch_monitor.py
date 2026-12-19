"""Start, measure, verify and stop only the monitors in benchmark fixtures."""
import json
import os
from pathlib import Path
import re
import select
import signal
import subprocess


class Monitor:
    def __init__(self, driver):
        self.driver = driver
        self.active = False
        self.before = None
        self.worker = None

    def track_worker(self, pid):
        # Pin this temporary repository's process for emergency cleanup.
        # Never send a signal by PID, which could have been recycled.
        fd = os.pidfd_open(pid)
        try:
            if not Path(f"/proc/{pid}/exe").samefile(self.driver.binary):
                raise RuntimeError("Unexpected worker executable")
        except BaseException:
            os.close(fd)
            raise
        self.worker = fd

    def git_query(self):
        d = self.driver
        d.command("fsmonitor--daemon", "status")
        probe = subprocess.run(
            [d.binary, "status", "--porcelain"], cwd=d.path, timeout=15,
            env=dict(d.env, GIT_TRACE_FSMONITOR="1"), capture_output=True, check=True,
        )
        token = re.search(rb"read fsmonitor extension successful '(builtin:[^']+)'",
                          probe.stderr)
        if (probe.stdout or not token or b"error:" in probe.stderr
                or b"refresh fsmonitor" not in probe.stderr):
            raise RuntimeError(f"Git fsmonitor query was not verified: {probe.stderr[-500:]!r}")
        return token[1].rsplit(b":", 1)

    def flow_status(self):
        status = json.loads(self.driver.command("monitor", "status", "--json"))
        if not status["running"] or not status["ready"] or not status["pid"]:
            raise RuntimeError("Flow monitor did not report a ready worker")
        return status

    def start(self):
        d = self.driver
        self.active = True
        if d.git:
            d.command("fsmonitor--daemon", "start", measure="monitor_start")
            # Enable the daemon for this driver's processes only.
            d.env.update(GIT_CONFIG_COUNT="3", GIT_CONFIG_KEY_2="core.fsmonitor",
                         GIT_CONFIG_VALUE_2="true")
            args = ("status", "--porcelain")
        else:
            info = json.loads(d.command("monitor", "start", "--json", measure="monitor_start"))
            self.track_worker(info["pid"])
            args = ("status",)
        clean = d.command(*args, measure="first_monitored_status")
        if (d.git and clean) or (not d.git and b"No local edits." not in clean):
            raise RuntimeError("Dirty fixture at monitor startup")
        self.before = self.git_query() if d.git else self.flow_status()
        if d.git:
            # Git 2.56's builtin token embeds the daemon PID.
            self.track_worker(int(self.before[0].split(b".")[1]))

    def finish(self):
        if self.driver.git:
            after = self.git_query()
            if self.before[0] != after[0] or self.before[1] == after[1]:
                raise RuntimeError("Git daemon changed or its token did not advance")
            observation = {"builtin_query_verified": True, "token_advanced": True}
        else:
            after = self.flow_status()
            if self.before["pid"] != after["pid"]:
                raise RuntimeError("Flow worker changed during measurements")
            observation = {key: after[key] - self.before[key]
                           for key in ("fast_scans", "full_scans")}
            if observation["fast_scans"] <= 0:
                raise RuntimeError("No fast Flow scans recorded")
        self.stop()
        observation["stopped"] = True
        return observation

    def stop(self):
        if not self.active:
            return
        try:
            self.shutdown()
        finally:
            if self.worker is not None:
                fd, self.worker = self.worker, None
                try:
                    if not select.select([fd], [], [], 3)[0]:
                        signal.pidfd_send_signal(fd, signal.SIGKILL)
                        raise RuntimeError("Monitor did not exit after stop")
                finally:
                    os.close(fd)
            self.active = False
        if not self.driver.git:
            status = json.loads(self.driver.command("monitor", "status", "--json"))
            if status["running"]:
                raise RuntimeError("Flow worker remained running")

    def shutdown(self):
        d = self.driver
        if d.git:
            # Avoid auto-launching another daemon during verification.
            d.env["GIT_CONFIG_COUNT"] = "2"
            d.command("fsmonitor--daemon", "stop", measure="monitor_stop")
            probe = subprocess.run([d.binary, "fsmonitor--daemon", "status"],
                                   cwd=d.path, env=d.env, capture_output=True, timeout=15)
            if probe.returncode != 1 or b"is not watching" not in probe.stdout:
                raise RuntimeError("Could not verify that Git fsmonitor stopped")
        else:
            d.command("monitor", "stop", "--json", measure="monitor_stop")
