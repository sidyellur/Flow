# Install the Flow CLI

This is an experimental, native CLI build. It includes no server or Rust toolchain.
Choose Linux x86-64 (glibc 2.35 or later) or macOS on Apple silicon.
The macOS CLI has no Apple Developer ID signature or notarization. If macOS blocks
it, build from source using the [Quickstart](https://github.com/sidyellur/Flow#quickstart).
File monitoring is available only on Linux.

Verify the archive from its download directory with
`shasum -a 256 -c ARCHIVE.tar.gz.sha256`, substituting the actual filename.
A checksum verifies file integrity. Get both files from the [official release](https://github.com/sidyellur/Flow/releases).

From the extracted directory check for another program named `flow`, including
Meta's JavaScript type checker, before adding this directory to your PATH.

```sh
command -v flow
./bin/flow --version
export PATH="$PWD/bin:$PATH"
```

The export lasts for the current shell. For persistent use, add the absolute
path of this `bin` directory to your shell profile. You can also keep using
the absolute path to the executable if the name is taken.

## Try a disposable project

Choose a writable, **case-sensitive** volume outside any existing checkout.
On macOS, choose APFS (Case-sensitive) when creating a new volume or disk image
in Disk Utility. The usual Mac startup volume treats letter case as equivalent.
Keep independent backups of important work.

```sh
# Start on the chosen volume, for example in /Volumes/FlowWork.
cd "$(mktemp -d "$PWD/flow-demo.XXXXXXXX")" || exit
flow init
printf 'Hello, Flow!\n' > hello.txt
flow save "First draft"
flow submit
flow doctor
```

The [local guide](https://github.com/sidyellur/Flow/blob/main/docs/local.md)
covers saving, inspecting and recovering work. Git is needed only for Git exchange.
