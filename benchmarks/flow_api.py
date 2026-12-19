"""Small checkout-free Flow driver. Requires an isolated benchmark server."""
from concurrent.futures import ThreadPoolExecutor
import http.client
import json
import os
import subprocess
import threading
import time
from urllib.parse import urlsplit


class ApiError(RuntimeError):
    def __init__(self, status, payload):
        super().__init__(f"HTTP {status}: {payload[:500]!r}")
        self.status = status
        try:
            self.details = json.loads(payload)
        except ValueError:
            self.details = {}


class Flow:
    def __init__(self, repo, uploads=8):
        self.uploads = uploads
        url = urlsplit(os.getenv("FLOW_URL", "http://127.0.0.1:3000"))
        self.conn_type = {"http": http.client.HTTPConnection,
                          "https": http.client.HTTPSConnection}[url.scheme]
        self.host = url.netloc
        self.token = os.environ["FLOW_TOKEN"]
        self.local = threading.local()
        self.lock = threading.Lock()
        self.receipts = {}
        self.body_bytes = self.requests = 0
        self.prefix = ""
        self.initial = self.call("/repos", {"name": repo})["head"]
        self.prefix = "/repos/" + repo

    def call(self, endpoint, obj=None, binary=False):
        if not hasattr(self.local, "conn"):
            self.local.conn = self.conn_type(self.host, timeout=120)
        headers = {"Authorization": "Bearer " + self.token}
        method = "GET" if obj is None else "POST"
        data = None
        if isinstance(obj, bytes):
            data = obj
            headers["Content-Type"] = "application/octet-stream"
        elif obj is not None:
            data = json.dumps(obj, separators=(",", ":")).encode()
            headers["Content-Type"] = "application/json"
        conn = self.local.conn
        conn.request(method, self.prefix + endpoint, data, headers)
        response = conn.getresponse()
        payload = response.read()
        with self.lock:
            self.requests += 1
            self.body_bytes += len(data or b"") + len(payload)
        if response.status >= 400:
            raise ApiError(response.status, payload)
        return payload if binary else json.loads(payload)

    def post_change(self, name, base, patch, key):
        return self.call("/changesets", {"workspace": name, "expected_head": base,
                                         "key": key, "message": name, "changes": patch})["id"]

    def seed(self, paths, bodies):
        self.call("/workspaces", {"name": "fixture", "branch": "main"})

        def upload(body):
            return self.call("/blobs", body)["hash"]

        t = time.perf_counter()
        with ThreadPoolExecutor(max_workers=self.uploads) as pool:
            hashes = list(pool.map(upload, bodies))
        self.upload_s = round(time.perf_counter() - t, 4)
        patch = {path: hashes[idx] for path, idx in paths.items()}
        base = self.post_change("fixture", self.initial, patch, "fixture-seed")
        return base, hashes

    def branch(self, target, base):
        self.call("/branches", {"name": target, "at": base})

    def head(self, target):
        return next(b["head"] for b in self.call("/branches") if b["name"] == target)

    def open(self, name, target, base, path):
        workspace = self.call("/workspaces", {"name": name, "branch": target, "at": base,
                                               "paths": [path]})
        assert workspace["head"] == base
        return self.call(f"/files/{path}?at={base}", binary=True)

    def save(self, name, base, path, content):
        blob = self.call("/blobs", content)["hash"]
        return self.post_change(name, base, {path: blob}, name + "-save"), blob

    def submit(self, name, target, path, revision):
        req = {"workspace": name, "expected_head": revision, "target": target,
               "key": name + "-submit"}
        for retry in range(100):
            try:
                outcome = self.call("/submissions", req)
                assert outcome["status"] == "integrated", outcome
                with self.lock:
                    self.receipts[name] = (req, outcome)
                return True, retry
            except ApiError as err:
                if err.status == 409 and err.details.get("code") == "conflict":
                    assert path in {c["path"] for c in err.details["conflicts"]}
                    return False, retry
                if not err.details.get("retryable"):
                    raise
                time.sleep(min(0.001 * (retry + 1), 0.05))
        raise RuntimeError("Flow submission retry limit exceeded")

    def verify_replays(self, target, published):
        """Replay accepted requests after the head moved, like a lost response."""
        count = 0
        for req, original in self.receipts.values():
            if req["target"] == target:
                assert self.call("/submissions", req) == original
                count += 1
        assert self.head(target) == published
        return count

    def ancestors(self, revision):
        history = self.call(f"/history?at={revision}&limit=10000")
        return {c["id"] for c in history}

    def tree(self, revision):
        return self.call("/tree?at=" + revision)

    def verify(self, revision, path, expected):
        assert self.call(f"/files/{path}?at={revision}", binary=True) == expected

    def disk(self):
        sizes = {}
        if objects := os.getenv("FLOW_DATA"):
            sizes["objects_allocated"] = int(subprocess.check_output(
                ["du", "-sB1", "--", objects]).split()[0])
        if container := os.getenv("FLOW_BENCH_PG_CONTAINER"):
            query = "SELECT pg_database_size(current_database())"
            database = os.environ["FLOW_BENCH_DB"]
            sizes["pg_database_size"] = int(subprocess.check_output(
                ["docker", "exec", container, "psql", "-U", os.getenv("FLOW_BENCH_PG_USER", "postgres"),
                 "-d", database,
                 "-A", "-t", "-c", query]))
        return sizes

    def traffic(self):
        return {"http_body_bytes": self.body_bytes, "http_requests": self.requests}
