"""Exercise CLI startup against real volumes, including case-insensitive APFS.

Set FLOW_CASE_SENSITIVE_DIR and FLOW_CASE_INSENSITIVE_DIR to existing writable
directories on the respective volumes. Without overrides, use the system temp
directory and skip only the cases that require a different filesystem.
"""

import json
import os
from pathlib import Path
import socketserver
import subprocess
import tempfile
import threading
import unittest


ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLOW_BIN", ROOT / "target/debug/flow")).resolve()


class Filesystem(unittest.TestCase):
    def volume(self, sensitive):
        variable = "FLOW_CASE_SENSITIVE_DIR" if sensitive else "FLOW_CASE_INSENSITIVE_DIR"
        temp = tempfile.TemporaryDirectory(dir=os.environ.get(variable))
        self.addCleanup(temp.cleanup)
        root = Path(temp.name).resolve()
        # Verify the fixture independently. A misconfigured CI mount must fail.
        (root / "probe").touch()
        observed = not (root / "PROBE").exists()
        (root / "probe").unlink()
        if observed != sensitive:
            if variable in os.environ:
                self.fail(f"Unexpected case behavior on {variable}={root.parent}")
            self.skipTest(f"Set {variable} to exercise this volume type")
        return root

    def flow(self, cwd, *args, refuse=False, **env):
        # No inherited credentials, proxies or Git on PATH. Import and export
        # must check the destination before attempting to run Git.
        result = subprocess.run(
            [BIN, "--json", *args], cwd=cwd,
            env={"HOME": str(cwd), "PATH": str(cwd / "no-tools"), **env},
            stdin=subprocess.DEVNULL, capture_output=True, timeout=15,
        )
        self.assertEqual(result.returncode, int(refuse), (args, result.stdout, result.stderr))
        if refuse:
            self.assertEqual(result.stdout, b"")
            error = json.loads(result.stderr)
            self.assertIn("case-sensitive", error["message"].lower(), error)
            self.assertFalse(error["retryable"])
            return
        return json.loads(result.stdout)

    def test_quickstart_and_case_distinct_history(self):
        root = self.volume(True)
        files = {".flow-case-keep.a": b"existing", ".flow-case-keep.A": b"distinct"}
        for name, data in files.items():
            (root / name).write_bytes(data)
        self.flow(root, "init")
        self.assertCountEqual([p.name for p in root.iterdir()], [".flow", *files])
        for name, data in (("A.txt", b"upper\n"), ("a.txt", b"lower\n")):
            (root / name).write_bytes(data)
            files[name] = data
        changes = self.flow(root, "status")["local_changes"]
        self.assertCountEqual([c["path"] for c in changes], files)
        revision = self.flow(root, "save", "First draft")["id"]
        self.flow(root, "submit")
        self.assertEqual(self.flow(root, "history")[0]["id"], revision)
        for name, data in files.items():
            self.assertEqual(bytes(self.flow(root, "show", revision, name)["bytes"]), data)
        self.assertEqual(self.flow(root, "status")["local_changes"], [])
        self.flow(root, "doctor")

    def test_init_preserves_existing_files_on_insensitive_volume(self):
        root = self.volume(False)
        keep = root / ".flow-case-keep.A"
        keep.write_bytes(b"keep me")
        self.flow(root, "init", refuse=True)
        self.assertEqual([p.name for p in root.iterdir()], [keep.name])
        self.assertEqual(keep.read_bytes(), b"keep me")

    def test_server_commands_refuse_before_contacting_server(self):
        root = self.volume(False)
        cwd = self.volume(True)
        requests = []

        class RecordConnection(socketserver.BaseRequestHandler):
            def handle(self):
                requests.append(self.client_address)

        with socketserver.TCPServer(("127.0.0.1", 0), RecordConnection) as server:
            url = "http://127.0.0.1:" + str(server.server_address[1])
            thread = threading.Thread(target=server.serve_forever, args=(0.01,))
            thread.start()
            try:
                existing = root / "empty"
                existing.mkdir()
                for dest in (root / "new", root / "nested" / "new", existing):
                    for args in (("init", "shop", dest), ("open", "shop", dest),
                                 ("open", "shop", dest, "--hybrid")):
                        with self.subTest(args=args):
                            self.flow(cwd, *args, refuse=True, FLOW_URL=url,
                                      FLOW_TOKEN="test-only-credential")
                            self.assertEqual(requests, [])
                            self.assertEqual(list(root.iterdir()), [existing])
                            self.assertEqual(list(existing.iterdir()), [])
            finally:
                server.shutdown()
                thread.join()

    def test_import_export_and_recovery_check_the_destination(self):
        root = self.volume(False)
        source = self.volume(True)
        checkout = source / "project"
        checkout.mkdir()
        self.flow(checkout, "init")
        (checkout / "single").write_bytes(b"content")
        self.flow(checkout, "save", "Only one name")
        archive = source / "project.flowbackup"
        self.flow(checkout, "backup", archive)
        dest = root / "result"
        for cwd, args in ((source, ("import", source, dest)),
                          (checkout, ("export", "--git", dest)),
                          (source, ("recover", archive, dest))):
            with self.subTest(args=args):
                self.flow(cwd, *args, refuse=True)
                self.assertEqual(list(root.iterdir()), [])
        # The same archive can still be used from the insensitive volume
        # when the destination supports case-distinct files.
        self.flow(root, "recover", archive, source / "copy")
        self.assertEqual((source / "copy" / "single").read_bytes(), b"content")


if __name__ == "__main__":
    unittest.main()
