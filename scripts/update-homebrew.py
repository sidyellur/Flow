"""Pin both CLI archives from a published Flow release in the Homebrew formula."""

import argparse
import json
from pathlib import Path
import re
import subprocess


FORMULA = Path(__file__).resolve().parents[1] / "Formula" / "flow-vcs.rb"


def render(formula, tag, release):
    if release["tag_name"] != tag or release["draft"] or release["prerelease"]:
        raise ValueError(f"{tag} must be a published stable release")
    version = tag[1:]
    assets = {a["name"]: a for a in release["assets"] if a["state"] == "uploaded"}
    formula, count = re.subn(r'^  version "[^"]+"$', f'  version "{version}"', formula, flags=re.M)
    if count != 1:
        raise ValueError("Expected one formula version")
    for platform in ("linux-x86_64", "macos-arm64"):
        name = f"flow-cli-{version}-{platform}.tar.gz"
        digest = assets.get(name, {}).get("digest") or ""
        if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
            raise ValueError(f"Missing archive or SHA-256 for {name}")
        pattern = rf'(-{platform}\.tar\.gz"\n    sha256 ")[0-9a-f]{{64}}"'
        formula, count = re.subn(pattern, rf'\g<1>{digest[7:]}"', formula)
        if count != 1:
            raise ValueError(f"Expected one formula checksum for {platform}")
    return formula


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag", help="Published version tag such as v0.5.1")
    args = parser.parse_args()
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", args.tag):
        parser.error("Expected a tag such as v0.5.1")
    release = json.loads(subprocess.check_output([
        "gh", "api", f"repos/sidyellur/Flow/releases/tags/{args.tag}",
    ]))
    try:
        result = render(FORMULA.read_text(), args.tag, release)
    except ValueError as error:
        parser.error(str(error))
    FORMULA.write_text(result)


if __name__ == "__main__":
    main()
