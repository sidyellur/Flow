"""CLI output and HTTP client boundaries, using only isolated loopback fixtures."""

from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import unittest


ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLOW_BIN", ROOT / "target/debug/flow")).resolve()
TOKEN = "dummy-test-token"
WORKSPACE = dict(name="ws", owner="test", branch="main", head="rev", base="rev", paths=[])


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.server.requests.append((self.path, self.headers.get("Authorization")))
        status, data = self.server.responses[self.path.partition("?")[0]]
        self.send_response(status)
        self.send_header("Connection", "close")
        if isinstance(data, int):
            # Advertise a long body and close immediately. A client waiting for
            # its contents would see a transport error instead of a size error.
            self.send_header("Content-Length", str(data))
            self.end_headers()
        elif isinstance(data, bytes):
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            self.wfile.write(f"{len(data):x}\r\n".encode() + data + b"\r\n0\r\n\r\n")
        else:
            body = json.dumps(data).encode()
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    do_POST = do_GET

    def log_message(self, *args):
        pass


class ClientBoundaries(unittest.TestCase):
    def setUp(self):
        sandbox = tempfile.TemporaryDirectory()
        self.addCleanup(sandbox.cleanup)
        self.root = Path(sandbox.name)
        self.env = {"HOME": sandbox.name, "FLOW_TOKEN": TOKEN}

    def server(self, responses):
        server = HTTPServer(("127.0.0.1", 0), Handler)
        server.responses = responses
        server.requests = []
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever, args=(0.01,))
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        return f"http://127.0.0.1:{server.server_port}", server.requests

    def flow(self, *args, cwd=None, stdout=subprocess.PIPE):
        return subprocess.run([BIN, *args], env=self.env, cwd=cwd or self.root,
                              stdin=subprocess.DEVNULL, stdout=stdout, stderr=subprocess.PIPE,
                              timeout=10)

    def test_plain_http_bypasses_environment_proxy(self):
        self.env["FLOW_URL"], origin = self.server({
            "/repos/demo/workspaces": (200, WORKSPACE),
            "/repos/demo/tree": (200, {}),
        })
        proxy_url, proxy = self.server({self.env["FLOW_URL"] + "/repos/demo/workspaces": (403, {})})
        self.env.update(HTTP_PROXY=proxy_url, ALL_PROXY=proxy_url)
        result = self.flow("open", "demo")
        self.assertEqual(proxy, [])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(origin[0], ("/repos/demo/workspaces", "Bearer " + TOKEN))

    def test_escape_sequences_are_data_in_diagnostics(self):
        detail = dict(code="error\x1b[0m", message="oops\x1b[2J\r\x07!", conflicts=[], retryable=False)
        self.env["FLOW_URL"], _ = self.server({"/repos/demo/workspaces": (403, detail)})
        human = self.flow("open", "demo")
        self.assertEqual(human.returncode, 1)
        self.assertIn("error�[0m: oops�[2J��!", human.stderr.decode())
        machine = self.flow("--json", "open", "demo")
        self.assertEqual(machine.returncode, 1)
        self.assertEqual(json.loads(machine.stderr), detail)
        self.assertNotIn(b"\x1b", machine.stderr)

    def test_rejects_oversized_responses_before_reading_the_body(self):
        mib = 1024 * 1024
        replies = {}
        self.env["FLOW_URL"], _ = self.server(replies)
        for status, size in [(403, 4 * mib + 1), (200, 32 * mib + 1)]:
            replies["/repos/demo/workspaces"] = (status, size)
            result = self.flow("open", "demo")
            self.assertEqual(result.returncode, 1)
            self.assertIn(b"response exceeds", result.stderr)
        replies["/repos/demo/workspaces"] = (200, WORKSPACE)
        replies["/repos/demo/tree"] = (200, {"demo.txt": "a" * 64})
        replies["/repos/demo/blobs/" + "a" * 64] = (200, 128 * mib + 1)
        result = self.flow("open", "demo", "with-files")
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"response exceeds", result.stderr)
        replies["/repos/demo/tree"] = (200, {})
        self.assertEqual(self.flow("open", "demo", "empty").returncode, 0)
        replies["/repos/demo/files/demo.txt"] = (200, 128 * mib + 1)
        result = self.flow("show", "rev", "demo.txt", cwd=self.root / "empty")
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"response exceeds", result.stderr)

    def test_chunked_error_body_cannot_exceed_limit(self):
        detail = dict(code="error", message="denied", conflicts=[], retryable=False)
        body = json.dumps(detail).encode().ljust(4 * 1024 * 1024 + 1)
        self.env["FLOW_URL"], _ = self.server({"/repos/demo/workspaces": (403, body)})
        result = self.flow("open", "demo")
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"response exceeds", result.stderr)

    def test_closed_stdout_is_a_quiet_exit(self):
        self.assertEqual(self.flow("init").returncode, 0)
        (self.root / "large").write_bytes(b"data" * 8192)
        self.assertEqual(self.flow("save", "seed").returncode, 0)
        # Close the reader before starting Flow to avoid a race with head(1).
        read, write = os.pipe()
        os.close(read)
        self.addCleanup(os.close, write)
        for args in [("status",), ("show", "HEAD", "large"),
                     ("--json", "show", "HEAD", "large")]:
            with self.subTest(args=args):
                result = self.flow(*args, stdout=write)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stderr, b"")

    @unittest.skipUnless(Path("/dev/full").exists(), "requires /dev/full")
    def test_non_pipe_stdout_errors_still_fail(self):
        self.assertEqual(self.flow("init").returncode, 0)
        with open("/dev/full", "wb") as target:
            result = self.flow("status", stdout=target)
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"flow:", result.stderr)
