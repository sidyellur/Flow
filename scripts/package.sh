#!/bin/sh
# Build a Linux release from a trusted checkout, excluding deployment secrets and test data.
set -eu
out=${1:?Usage: sh scripts/package.sh /path/to/output-directory}
out=$(cd "$out" && pwd)
cd "$(dirname "$0")/.."
if [ "$(uname -sm)" != 'Linux x86_64' ]; then
    echo 'Build on Linux x86-64.' >&2
    exit 1
fi
name=flow-0.5.1-linux-x86_64
if [ -e "$out/$name.tar.gz" ] || [ -e "$out/$name.tar.gz.sha256" ]; then
    echo 'Use an empty output directory.' >&2
    exit 1
fi
# Keep the offline CLI's dependency features identical to the benchmark
# build, independent of the server's enabled features.
cargo build --locked --release -p flow-server
cargo build --locked --release -p flow-cli
stage=$(mktemp -d "${TMPDIR:-/tmp}/flow-pack.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
package="$stage/$name"
mkdir -p "$package"/bin "$package"/examples "$package"/scripts "$package"/benchmarks
install -m 755 "${CARGO_TARGET_DIR:-target}"/release/flow "${CARGO_TARGET_DIR:-target}"/release/flow-server "$package/bin/"
cp LICENSE README.md compose.yaml "$package/"
cp --parents Cargo.toml Cargo.lock migrations/*.sql crates/flow-server/build.rs crates/*/Cargo.toml crates/*/src/*.rs crates/flow-cli/src/monitor/*.rs crates/flow-core/src/merge/*.rs tests/*.md tests/*.py "$package/"
cp Dockerfile "$package/Dockerfile.source"
cp scripts/INSTALL.md.in "$package/INSTALL.md"
cp scripts/backup.sh scripts/restore.sh scripts/setup.sh scripts/smoke.py "$package/scripts/"
cp examples/agent.py "$package/examples/"
cp --parents docs/*.md docs/decisions/*.md benchmarks/*.md benchmarks/*.py "$package/"
if [ -d benchmarks/results ]; then
    find benchmarks/results -type f -name '*.json' -exec cp --parents {} "$package/" \;
fi

# Use the same runtime stage and Compose services as a source deployment.
sed -n '/^FROM debian:/,$p' Dockerfile |
    sed 's|^COPY --from=builder /flow-server |COPY --chmod=0755 bin/flow-server |' > "$package/Dockerfile"
printf '*\n!bin/flow-server\n' > "$package/.dockerignore"
tar --sort=name --owner=0 --group=0 --mtime=@0 -czf "$stage/$name.tar.gz" -C "$stage" "$name"
mv "$stage/$name.tar.gz" "$out/"
(cd "$out" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
echo "$out/$name.tar.gz"
