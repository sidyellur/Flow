#!/bin/sh
# Native, CLI-only archives. Build from a trusted checkout on the target OS.
set -eu
out=${1:?Usage: sh scripts/package-cli.sh /path/to/output-directory}
out=$(cd "$out" && pwd)
cd "$(dirname "$0")/.."
case "$(uname -sm)" in
    'Linux x86_64') platform=linux-x86_64 ;;
    'Darwin arm64') platform=macos-arm64 ;;
    *) echo 'Use Linux x86-64 or macOS on Apple silicon.' >&2; exit 1 ;;
esac

cargo build --locked --release -p flow-cli
binary=${CARGO_TARGET_DIR:-target}/release/flow
version=$("$binary" --version | awk '$1 == "flow" {print $2}')
test -n "$version"
name=flow-cli-$version-$platform
archive=$name.tar.gz
if [ -e "$out/$archive" ] || [ -e "$out/$archive.sha256" ]; then
    echo 'Choose a new output directory.' >&2
    exit 1
fi

stage=$(mktemp -d "${TMPDIR:-/tmp}/flow-cli.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
mkdir -p "$stage/$name/bin"
install -m 755 "$binary" "$stage/$name/bin/flow"
cp LICENSE "$stage/$name/"
cp scripts/CLI-INSTALL.md "$stage/$name/INSTALL.md"
COPYFILE_DISABLE=1 tar -czf "$stage/$archive" -C "$stage" "$name"
(cd "$stage" && shasum -a 256 "$archive" > "$archive.sha256")
mv "$stage/$archive" "$stage/$archive.sha256" "$out/"
echo "$out/$archive"
