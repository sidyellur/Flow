"""Save a clean Flow source checkout in a disposable local instance and reopen it."""

from pathlib import Path
import os
import subprocess
import tempfile
import uuid


ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLOW_BIN", ROOT / "target/debug/flow")).resolve()


def flow(cwd, *args):
    subprocess.run([BIN, *args], cwd=cwd, check=True, timeout=90)


def snapshot(directory):
    return {
        p.relative_to(directory): p.read_bytes()
        for p in directory.rglob("*")
        if ".flow" not in p.relative_to(directory).parts and p.is_file()
    }


def main():
    # Export only committed files. Never upload untracked credentials or build caches.
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    name = "self-test-" + uuid.uuid4().hex
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        flow(root, "init", name, "source")
        work = root / "source"
        flow(work, "start", "Import Flow")
        archive = subprocess.check_output(["git", "archive", revision], cwd=ROOT)
        subprocess.run(["tar", "-xf", "-"], input=archive, cwd=work, check=True)
        expected = snapshot(work)
        assert Path("Cargo.lock") in expected
        flow(work, "save", "Import Flow " + revision)
        flow(work, "submit")
        flow(root, "open", name, "reopened")
        restored = snapshot(root / "reopened")
        if expected != restored:
            paths = sorted(p for p in expected.keys() | restored.keys()
                           if expected.get(p) != restored.get(p))
            raise RuntimeError(f"Missing or changed paths: {paths}")
        print(f"Verified {len(expected)} file paths and contents from {revision}")


if __name__ == "__main__":
    main()
