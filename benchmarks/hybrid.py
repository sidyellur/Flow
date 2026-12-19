#!/usr/bin/env python3
"""One shared main, ten owners, one isolated checkout and one change per agent."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from copy import copy
import json
from math import ceil
import os
from pathlib import Path
import secrets
import selectors
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Barrier, Lock
from time import perf_counter

from flow_api import Flow

OWNERS = 10
SIZE = 512
HOT = 5
SEED = b"configuration".ljust(SIZE - 1, b".") + b"\n"


def owner(i):
    return f"human{i % OWNERS:02}"


def agent(i):
    return f"agent{i:04}"


def path(i):
    return f"component-{i:04}/item.txt"


def content(i):
    return f"{owner(i)} {agent(i)}\n".encode().ljust(SIZE, b".")


def check(ok, message):
    if not ok:
        raise RuntimeError(message)


def allocated(root):
    return int(subprocess.check_output(["du", "-sB1", "--", root]).split()[0])


def command(cwd, env, *args, data=None, conflict=None):
    p = subprocess.run(args, input=data, cwd=cwd, env=env, capture_output=True, timeout=300)
    if p.returncode == 1 and conflict and conflict(p):
        return None
    if p.returncode:
        raise RuntimeError(f"{cwd.name}: {args[:3]}: {p.stderr[:500]!r} {p.stdout[:500]!r}")
    return p.stdout


def timings(seconds):
    seq = sorted(seconds)
    return {f"p{p}_ms": round(1000 * seq[ceil(p * len(seq) / 100) - 1], 3)
            for p in (50, 95, 100)}


def phase(name, count, workers, action):
    """All jobs offered at once. Include scheduling delay in completion metrics."""
    workers = min(workers, count)
    start = []
    ready = Barrier(workers + 1, action=lambda: start.append(perf_counter()), timeout=60)

    def run(i):
        if i < workers:
            ready.wait()
        begin = perf_counter()
        action(i)
        return begin, perf_counter()

    with ThreadPoolExecutor(workers) as pool:
        jobs = [pool.submit(run, i) for i in range(count)]
        ready.wait()
        errors = [err for job in jobs if (err := job.exception()) is not None]
        if errors:
            raise RuntimeError(f"{name}: {len(errors)}/{count} failed") from errors[0]
        spans = [job.result() for job in jobs]

    peak = active = 0
    for _, delta in sorted(event for b, e in spans for event in ((b, 1), (e, -1))):
        active += delta
        peak = max(active, peak)
    wall = max(e for b, e in spans) - start[0]
    print(f"{name}: {wall:.3f}s, {peak} peak operations in flight", file=sys.stderr, flush=True)
    return {
        "wall_s": round(wall, 6),
        "agents_per_s": round(count / wall, 2),
        "peak_active": peak,
        "service": timings(e - b for b, e in spans),
        "completion": timings(e - start[0] for b, e in spans),
    }


class Checkouts:
    def __init__(self, root, count, collisions):
        self.ids = range(count)
        self.root = root
        self.hot = [f"shared-{j}.txt" for j in range(HOT)] if collisions else []
        self.paths = [path(i) for i in self.ids]
        # Interleave competing edits with regular submissions from different owners.
        if collisions:
            for j in range(count // 10):
                self.paths[j * 10 + j % 10] = self.hot[j % HOT]
        self.accepted = [True] * count
        self.rejected_at = [None] * count
        self.attempts = [[] for i in self.ids]
        self.env = {"PATH": os.environ["PATH"], "HOME": str(root), "LANG": "C"}

    def dir(self, i):
        return self.root / agent(i)

    def edit(self, i):
        target = self.dir(i) / self.paths[i]
        if self.paths[i] in self.hot:
            check(target.read_bytes() == SEED, f"bad seed for {agent(i)}")
        else:
            target.parent.mkdir()
        target.write_bytes(self.expected(i))

    def line(self, i):
        return f"{owner(i)} {agent(i)}".encode().ljust(SIZE - 1, b".") + b"\n"

    def expected(self, i):
        return SEED + self.line(i) if self.paths[i] in self.hot else content(i)

    def submit(self, i):
        self.integrate(i)
        if not self.accepted[i]:
            self.rejected_at[i] = perf_counter()

    def recover(self, paused):
        # Coordinate retries in the driver. Each path gets a FIFO, so a
        # recovery sees every earlier successful addition to that path.
        queues = {p: [] for p in self.hot}
        bodies = {}
        for i in self.ids:
            if not self.accepted[i]:
                queues[self.paths[i]].append(i)
            elif self.paths[i] in queues:
                bodies[self.paths[i]] = self.expected(i)
        done = {}

        def recover_path(j):
            name = self.hot[j]
            for i in sorted(queues[name], key=self.rejected_at.__getitem__):
                for attempt in range(2, 102):
                    workspace = f"{agent(i)}-retry-{attempt}"
                    accepted, tip = self.retry(i, workspace)
                    self.attempts[i].append((tip, accepted))
                    if accepted:
                        done[i] = perf_counter()
                        bodies[name] += self.line(i)
                        break
                else:
                    raise RuntimeError(f"{agent(i)} exhausted its recovery attempts")

        resume = perf_counter()
        with ThreadPoolExecutor(len(self.hot)) as pool:
            list(pool.map(recover_path, range(len(self.hot))))
        wall = max(done.values()) - resume
        elapsed = [paused - self.rejected_at[i] + t - resume for i, t in done.items()]
        counts = [1 + len(attempts) for attempts in self.attempts]
        self.final_bodies = bodies
        return {"wall_s": round(wall, 6), "recovered": len(done),
                "rejection_to_integration": timings(elapsed),
                "attempts_per_change": round(sum(counts) / len(counts), 4),
                "attempt_histogram": {n: counts.count(n) for n in sorted(set(counts))},
                "attempts_by_rejected_agent": {agent(i): counts[i] for i in self.ids if counts[i] > 1}}

    def check_recovery(self, head, tree, history):
        winners = self.winners(tree, history)
        for i in self.ids:
            attempts = self.attempts[i]
            check(self.accepted[i] or (attempts and attempts[-1][1]), "unresolved change")
            for tip, accepted in attempts:
                check((tip in history) == accepted, f"unexpected retry ancestry for {agent(i)}")
        self.verify_files(winners, [head] * len(self.ids), self.final_bodies)
        return len(history)

    def winners(self, tree, ancestors):
        winners = [i for i in self.ids if self.accepted[i]]
        check(len(winners) == len(set(self.paths)) == len({self.paths[i] for i in winners}),
              "expected a single winner per path")
        check(set(tree) == set(self.paths), "unexpected main tree")
        check(self.initial in ancestors, "missing base revision")
        for i in self.ids:
            check((self.tips[i] in ancestors) == self.accepted[i],
                  f"unexpected ancestry for {agent(i)}")
        return winners


class GitCheckouts(Checkouts):
    def __init__(self, root, count, remote, collisions):
        super().__init__(root, count, collisions)
        self.repo = remote
        self.merge_queue = Lock()
        self.env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL="/dev/null",
                        GIT_CONFIG_COUNT="2", GIT_CONFIG_KEY_0="gc.auto", GIT_CONFIG_VALUE_0="0",
                        GIT_CONFIG_KEY_1="maintenance.auto", GIT_CONFIG_VALUE_1="false",
                        GIT_AUTHOR_NAME="integrator", GIT_AUTHOR_EMAIL="integrator@example.invalid",
                        GIT_COMMITTER_NAME="integrator", GIT_COMMITTER_EMAIL="integrator@example.invalid")
        self.git("init", "--bare", "-q", "-b", "main")
        entries = ""
        if self.hot:
            blob = self.git("hash-object", "-w", "--stdin", data=SEED)
            entries = "".join(f"100644 blob {blob}\t{name}\n" for name in self.hot)
        tree = self.git("mktree", data=entries.encode())
        self.initial = self.git("commit-tree", tree, "-m", "Start")
        self.git("update-ref", "refs/heads/main", self.initial)
        self.head = self.initial

    def disk(self):
        return {"checkouts": allocated(self.root), "bare": allocated(self.repo)}

    def git(self, *args, data=None):
        return command(self.repo, self.env, "git", *args, data=data).decode().strip()

    def client(self, i, *args, cwd=None):
        name, email = agent(i), f"{agent(i)}@{owner(i)}.example.invalid"
        env = dict(self.env, GIT_AUTHOR_NAME=name, GIT_AUTHOR_EMAIL=email,
                   GIT_COMMITTER_NAME=name, GIT_COMMITTER_EMAIL=email)
        return command(cwd or self.dir(i), env, "git", *args)

    def open(self, i):
        command(self.root, self.env, "git", "clone", "--local", "--no-hardlinks", "-q",
                str(self.repo), str(self.dir(i)))

    def save(self, i):
        self.client(i, "add", "--", self.paths[i])
        self.client(i, "commit", "-qm", agent(i))

    def ref(self, i):
        return "refs/heads/" + owner(i) + "/" + agent(i)

    def replicate(self, i):
        self.client(i, "push", "-q", "origin", "HEAD:" + self.ref(i))

    def verify_files(self, ids, revisions, final=None):
        lookups = "".join(f"{revisions[i]}:{self.paths[i]}\n" for i in ids).encode()
        batch = command(self.repo, self.env, "git", "cat-file", "--batch", data=lookups)
        offset = 0
        for i in ids:
            stop = batch.index(b"\n", offset)
            expected = (final or {}).get(self.paths[i], self.expected(i))
            check(batch[offset:stop].endswith(f" blob {len(expected)}".encode()), f"missing {self.paths[i]}")
            offset = stop + 1
            check(batch[offset:offset + len(expected)] == expected, f"bad bytes for {self.paths[i]}")
            offset += len(expected) + 1
        check(offset == len(batch), "extra batch output")

    def verify_replicas(self):
        refs = self.git("for-each-ref", "--format=%(refname) %(objectname) %(authorname) %(authoremail:trim)")
        found = {name: (oid, author, email) for name, oid, author, email
                 in map(str.split, refs.splitlines())}
        check(len(found) == len(self.ids) + 1 and found["refs/heads/main"][0] == self.initial,
              "unexpected refs or main changed during replication")
        self.tips = []
        for i in self.ids:
            oid, author, email = found[self.ref(i)]
            check((author, email) == (agent(i), f"{agent(i)}@{owner(i)}.example.invalid"),
                  f"bad attribution for {agent(i)}")
            self.tips.append(oid)
        self.verify_files(self.ids, self.tips)

    def integrate(self, i):
        self.accepted[i] = self.merge(i, self.tips[i], self.initial)

    def merge(self, i, tip, base):
        # One server queue. CAS keeps the same precondition as an atomic merge.
        if self.head == base:
            new = tip
        else:
            merged = command(self.repo, self.env, "git", "merge-tree", "--write-tree",
                             "--name-only", self.head, tip,
                             conflict=lambda p: p.stdout.decode().splitlines()[1:3] == [self.paths[i], ""])
            if merged is None:
                return False
            tree = merged.decode().strip()
            new = self.git("commit-tree", tree, "-p", self.head, "-p", tip, "-m", agent(i))
        self.git("update-ref", "refs/heads/main", new, self.head)
        self.head = new
        return True

    def retry(self, i, workspace):
        cwd = self.root / workspace
        name = self.paths[i]
        # Reuse the local bare repository's objects without making a full
        # physical copy of every other agent's blobs on each recovery.
        command(self.root, self.env, "git", "clone", "--shared", "--no-checkout",
                "--single-branch", "-q", str(self.repo), str(cwd))

        def git(*args):
            return self.client(i, *args, cwd=cwd)

        git("sparse-checkout", "set", "--no-cone", "/" + name)
        git("checkout", "-q", "main")
        with (cwd / name).open("ab") as f:
            f.write(self.line(i))
        git("add", "--", name)
        git("commit", "-qm", workspace)
        git("push", "-q", "origin", "HEAD:refs/heads/" + owner(i) + "/" + workspace)
        tip, base = git("rev-parse", "HEAD", "HEAD^").decode().split()
        with self.merge_queue:
            return self.merge(i, tip, base), tip

    def verify_recovery(self):
        self.git("fsck", "--strict", "--no-dangling")
        tree = self.git("ls-tree", "-r", "--name-only", "main").splitlines()
        return self.check_recovery("main", tree, set(self.git("rev-list", "main").splitlines()))

    def verify_main(self):
        tree = self.git("ls-tree", "-r", "--name-only", "main")
        ancestors = set(self.git("rev-list", "main").splitlines())
        winners = self.winners(tree.splitlines(), ancestors)
        self.verify_files(winners, ["main"] * len(self.ids))
        self.verify_files([i for i in self.ids if not self.accepted[i]], self.tips)
        self.git("fsck", "--strict", "--no-dangling")
        return len(ancestors)


class FlowCheckouts(Checkouts):
    def __init__(self, root, count, workers, collisions):
        super().__init__(root, count, collisions)
        self.workers = workers
        self.binary = str(Path(os.environ.get("FLOW_BIN", "target/release/flow")).resolve())
        self.env["FLOW_URL"] = os.environ["FLOW_URL"]
        self.name = "hybrid-" + secrets.token_hex(8)
        print(f"Creating Flow repository {self.name}", file=sys.stderr, flush=True)
        api = self.api = Flow(self.name)
        self.initial = api.initial
        if self.hot:
            self.initial, _ = api.seed({name: 0 for name in self.hot}, [SEED])
            check(api.submit("fixture", "main", self.hot[0], self.initial)[0], "seed failed")
        humans = []
        for i in range(OWNERS):
            human = copy(api)
            human.token = secrets.token_hex(32)
            api.call("/members", {"name": owner(i), "actor_type": "human", "role": "writer",
                                  "token": human.token})
            humans.append(human)
        self.tokens = [secrets.token_hex(32) for i in self.ids]
        self.local_ids = [None] * count

        def delegate(i):
            humans[i % OWNERS].call("/agents", {"name": agent(i), "role": "writer",
                                               "token": self.tokens[i]})

        self.parallel(delegate)
        registered = {(a["name"], a["owner"]) for a in api.call("/agents")
                      if a["role"] == "writer" and a["active"]}
        check(registered == {(agent(i), owner(i)) for i in self.ids}, "bad agent registry")

    def disk(self):
        return {"checkouts": allocated(self.root), **self.api.disk()}

    def parallel(self, func, ids=None):
        with ThreadPoolExecutor(self.workers) as pool:
            list(pool.map(func, self.ids if ids is None else ids))

    def client(self, i, *args, conflict=None, cwd=None):
        env = dict(self.env, FLOW_TOKEN=self.tokens[i], FLOW_AUTHOR=agent(i))
        cwd = cwd or (self.root if args[0] == "open" else self.dir(i))
        return command(cwd, env, self.binary, *args, conflict=conflict)

    def open(self, i):
        self.client(i, "open", self.name, str(self.dir(i)), "--hybrid", "--workspace", agent(i))

    def save(self, i):
        self.local_ids[i] = json.loads(self.client(i, "save", agent(i), "--json"))["id"]

    def workspaces(self):
        return [w for w in self.api.call("/workspaces") if w["name"] != "fixture"]

    def verify_private(self):
        workspaces = self.workspaces()
        check(len(workspaces) == len(self.ids) and
              all(w["head"] == self.initial for w in workspaces) and
              self.api.head("main") == self.initial, "local save leaked to server")

    def replicate(self, i):
        self.client(i, "checkpoint")

    def verify_files(self, ids, revisions, final=None):
        def verify(i):
            data = self.api.call(f"/files/{self.paths[i]}?at={revisions[i]}", binary=True)
            check(data == (final or {}).get(self.paths[i], self.expected(i)), f"bad bytes for {self.paths[i]}")

        self.parallel(verify, ids)

    def verify_replicas(self):
        workspaces = {w["name"]: w for w in self.workspaces()}
        check(len(workspaces) == len(self.ids) and self.api.head("main") == self.initial,
              "unexpected workspaces or main changed during replication")
        self.tips = []
        for i in self.ids:
            w = workspaces[agent(i)]
            check(w["owner"] == agent(i) and w["base"] == self.initial,
                  f"bad workspace for {agent(i)}")
            self.tips.append(w["head"])
        self.verify_files(self.ids, self.tips)

    def integrate(self, i):
        self.accepted[i] = self.publish(i, self.dir(i))

    def publish(self, i, cwd):
        def conflict(p):
            err = json.loads(p.stderr)
            return err["code"] == "conflict" and [c["path"] for c in err["conflicts"]] == [self.paths[i]]

        return self.client(i, "submit", "--server", "--json", cwd=cwd, conflict=conflict) is not None

    def retry(self, i, workspace):
        cwd = self.root / workspace
        name = self.paths[i]
        self.client(i, "open", self.name, str(cwd), "--hybrid", "--workspace", workspace, "--sparse", name)
        with (cwd / name).open("ab") as f:
            f.write(self.line(i))
        self.client(i, "save", workspace, cwd=cwd)
        tip = json.loads(self.client(i, "checkpoint", "--json", cwd=cwd))["remote"]
        return self.publish(i, cwd), tip

    def verify_recovery(self):
        head = self.api.head("main")
        return self.check_recovery(head, self.api.tree(head), self.api.ancestors(head))

    def verify_main(self):
        head = self.api.head("main")
        history = {c["id"]: c for c in self.api.call(f"/history?at={head}&limit=10000")}
        winners = self.winners(self.api.tree(head), history)

        def verify_origin(i):
            details = self.api.call("/changesets/" + self.tips[i])
            c, cp = details["commit"], details["checkpoint"]
            check(c["author"] == cp["author"] == agent(i) and c["author_type"] == "agent"
                  and cp["owner"] == owner(i) and cp["workspace"] == agent(i)
                  and cp["base"] == self.initial and cp["local_id"] == self.local_ids[i]
                  and cp["repo"] == self.name and cp["revision"] == self.tips[i],
                  f"bad checkpoint attribution for {agent(i)}")

        self.parallel(verify_origin)
        self.verify_files(winners, [head] * len(self.ids))
        self.verify_files([i for i in self.ids if not self.accepted[i]], self.tips)
        return len(history)

    def activity(self, hot=False):
        """One authenticated HTTP connection per agent. Dispatch without waiting for replies."""
        api = self.api
        shared = ["shared/hot.txt" if hot else f"shared/{i // 2}.txt" for i in self.ids]
        payloads = [json.dumps({
            "workspace": agent(i), "task": agent(i), "ttl_seconds": 300,
            "paths": [{"path": path(i)}, {"path": shared[i], "lines": [2, 3]}],
        }).encode() for i in self.ids]
        with ExitStack() as stack:
            poll = stack.enter_context(selectors.DefaultSelector())
            conns = [api.conn_type(api.host, timeout=120) for i in self.ids]
            for conn in conns:
                stack.callback(conn.close)
            self.parallel(lambda i: conns[i].connect())
            for i in self.ids:
                poll.register(conns[i].sock, selectors.EVENT_READ, i)
            start = perf_counter()
            for i in self.ids:
                headers = {"Authorization": "Bearer " + self.tokens[i], "Content-Type": "application/json"}
                conns[i].request("POST", api.prefix + "/activity", payloads[i], headers)
            sent = perf_counter()
            waiting = len(conns) - len(poll.select(0))
            completed = []
            while len(completed) < len(conns):
                ready = poll.select(120)
                check(ready, "activity response timeout")
                for key, _ in ready:
                    poll.unregister(key.fileobj)
                    i = key.data
                    response = conns[i].getresponse()
                    body = response.read()
                    check(response.status == 200, f"activity {i}: HTTP {response.status} {body[:200]!r}")
                    check(json.loads(body)["actor"] == agent(i), "activity response mismatch")
                    completed.append(perf_counter() - start)
        reports = {row["workspace"]: row for row in api.call("/activity")}
        check(len(reports) == len(self.ids), "missing activity")
        expected = len(self.ids) - 1 if hot else 1
        for i in self.ids:
            row = reports[agent(i)]
            check(row["owner"] == owner(i) and row["actor"] == agent(i), "wrong actor")
            peers = {o["actor"] for o in row["overlaps"]
                     if o["actor"] == o["workspace"] and o["path"] == o["other_path"] == shared[i]}
            check(len(peers) == len(row["overlaps"]) == min(expected, 16)
                  and row["truncated"] == (expected > 16)
                  and agent(i) not in peers and all(p in reports for p in peers)
                  and (hot or peers == {agent(i ^ 1)}), f"bad overlap for {agent(i)}")
        return {"connections": len(conns), "dispatch_s": round(sent - start, 6),
                "pending_after_dispatch": waiting, "wall_s": round(max(completed), 6),
                "completion": timings(completed), "verified_actors": len(self.ids)}


def benchmark(args, root, remote):
    count, workers = args.agents, args.workers
    git = args.system == "git"
    start = perf_counter()
    clients = (GitCheckouts(root, count, remote, args.collisions) if git else
               FlowCheckouts(root, count, workers, args.collisions))
    result = {
        "system": args.system, "owners": OWNERS, "agents": count, "workers": workers,
        "bytes_per_agent": SIZE,
        "provision_s": round(perf_counter() - start, 6),
        "hot_files": len(clients.hot),
    }
    disk = result["disk_bytes"] = {"provision": clients.disk()}
    result["open"] = phase("open", count, workers, clients.open)
    disk["open"] = clients.disk()
    for i in clients.ids:
        clients.edit(i)
    result["save"] = phase("save", count, workers, clients.save)
    disk["save"] = clients.disk()
    if not git:
        clients.verify_private()
    result["replicate"] = phase("replicate", count, workers, clients.replicate)
    disk["replicate"] = clients.disk()
    clients.verify_replicas()
    result["integrate"] = phase("integrate", count, 1 if git else workers, clients.submit)
    paused = perf_counter()
    disk["integrate"] = clients.disk()
    result["shared_history_size"] = clients.verify_main()
    result["integrated"] = sum(clients.accepted)
    result["conflicts"] = count - result["integrated"]
    if not git:
        result["repo"] = clients.name
    result["verified_agents"] = count
    result["total_s"] = round(sum(result[k]["wall_s"] for k in ("save", "replicate", "integrate")), 6)
    if args.collisions:
        recovery = result["recovery"] = clients.recover(paused)
        disk["recovery"] = clients.disk()
        recovery["shared_history_size"] = clients.verify_recovery()
        total = result["resolved_total_s"] = round(result["total_s"] + recovery["wall_s"], 6)
        recovery["share_pct"] = round(100 * recovery["wall_s"] / total, 2)
    if args.with_activity:
        run_bursts(result, clients)
    return result


def run_bursts(result, clients):
    for key in ("activity", "activity_hot"):
        try:
            result[key] = clients.activity(hot=(key == "activity_hot"))
        except Exception as err:
            # Preserve completed CLI measurements if the separate load test fails.
            result[key] = {"error": str(err)}
            break


def activity_only(args, root):
    clients = FlowCheckouts(root, args.agents, args.workers, False)

    def provision(i):
        actor = copy(clients.api)
        actor.token = clients.tokens[i]
        actor.call("/workspaces", {"name": agent(i), "branch": "main"})

    clients.parallel(provision)
    result = {"repo": clients.name, "owners": OWNERS, "agents": args.agents, "system": "flow"}
    run_bursts(result, clients)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("system", choices=("git", "flow"))
    parser.add_argument("--agents", type=int, required=True)
    parser.add_argument("--workers", type=int, default=48)
    parser.add_argument("--temp-dir", type=Path, help="parent for disposable checkouts")
    parser.add_argument("--remote-dir", type=Path, help="parent for disposable bare Git remote")
    parser.add_argument("--collisions", action="store_true",
                        help="assign 10%% of agents to append to five tracked files and retry conflicts")
    activity = parser.add_mutually_exclusive_group()
    activity.add_argument("--with-activity", action="store_true",
                          help="also test activity after clean Flow run")
    activity.add_argument("--activity-only", action="store_true",
                          help="test only Flow activity with fresh delegated agents and workspaces")
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    if args.agents <= 0 or args.agents % OWNERS or args.workers < 1:
        parser.error("agents must be a positive multiple of ten and workers must be positive")
    if args.collisions and args.agents < 100:
        parser.error("use at least 100 agents with --collisions")
    if (args.activity_only or args.with_activity) and (args.system != "flow" or args.collisions):
        parser.error("activity options require flow without --collisions")
    with TemporaryDirectory(dir=args.temp_dir) as tmp, TemporaryDirectory(dir=args.remote_dir) as remote:
        root = Path(tmp).resolve()
        result = (activity_only(args, root) if args.activity_only else
                  benchmark(args, root, Path(remote).resolve()))
    report = json.dumps(result, indent=2) + "\n"
    if args.out:
        args.out.write_text(report)
    else:
        print(report, end="")
    for key in ("activity", "activity_hot"):
        if "error" in result.get(key, {}):
            sys.exit(f"{key} failed: {result[key]['error']}")


if __name__ == "__main__":
    main()
