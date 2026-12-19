"""Create and verify a Flow submission over HTTP without a local checkout.

Use a disposable server. With no argument, create an example repository as the
bootstrap admin. With an existing repository name, supply a writer's token. Both
modes submit a new file to main and leave the workspace available for inspection.
"""

import argparse
import json
import os
import re
import secrets
import sys
from urllib.error import HTTPError
from urllib.request import HTTPRedirectHandler, Request, build_opener


class NoRedirect(HTTPRedirectHandler):
    """Do not forward a bearer token to a redirected host."""

    def redirect_request(self, *args):
        return None


http = build_opener(NoRedirect)
base = os.environ.get("FLOW_URL", "http://127.0.0.1:3000").rstrip("/")


def call(token, path, body=None, *, raw=False):
    headers = {"Authorization": f"Bearer {token}"}
    if isinstance(body, bytes):
        headers["Content-Type"] = "application/octet-stream"
    elif body is not None:
        headers["Content-Type"] = "application/json"
        body = json.dumps(body).encode()
    req = Request(base + path, data=body, headers=headers)
    try:
        with http.open(req, timeout=30) as response:
            return response.read() if raw else json.load(response)
    except HTTPError as error:
        # An automated production client should distinguish stale heads from
        # transient failures. For this demo we stop and show the server's advice.
        sys.exit(f"HTTP {error.code}: {error.read().decode(errors='replace')}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repo", nargs="?", help="existing test repository")
    args = parser.parse_args()
    if args.repo and not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,63}", args.repo):
        parser.error("pass a repository name, without a URL or path")
    token = os.environ.get("FLOW_TOKEN")
    if not token:
        parser.error("set FLOW_TOKEN for the disposable test deployment")
    suffix = secrets.token_hex(6)
    repo = args.repo or f"demo-{suffix}"
    prefix = f"/repos/{repo}"

    if not args.repo:
        call(token, "/repos", {"name": repo})
        writer = secrets.token_urlsafe(32)
        call(token, prefix + "/members", {"name": "bot", "role": "writer", "token": writer})
        token = writer

    name = f"task-{suffix}"
    path = f"reports/{suffix}.txt"
    print(f"Repository {repo}, workspace {name}")
    ws = call(token, prefix + "/workspaces", {"name": name, "branch": "main", "paths": [path]})
    data = b"This file was created through the Flow HTTP API.\n"
    blob = call(token, prefix + "/blobs", data)
    revision = call(token, prefix + "/changesets", {
        "workspace": name,
        "expected_head": ws["head"],
        "message": "Add agent report",
        "changes": {path: blob["hash"]},
        "key": f"save-{suffix}",
    })
    submit = {
        "workspace": name,
        "expected_head": revision["id"],
        "target": "main",
        "key": f"submit-{suffix}",
    }
    result = call(token, prefix + "/submissions", submit)
    # Simulate a lost response. Exact replay must not publish a second revision.
    if call(token, prefix + "/submissions", submit) != result:
        sys.exit("Unexpected replay response")
    print(json.dumps(result, indent=2))
    at = result["candidate"]
    if call(token, f"{prefix}/files/{path}?at={at}", raw=True) != data:
        sys.exit("Readback failed")
    print(f"Verified {path} at {at}")
    if result["status"] == "pending_review":
        print("An administrator must approve this candidate before integration.")


if __name__ == "__main__":
    main()
