# Flow with Homebrew

Homebrew installs the local CLI for Apple silicon macOS and Linux x86-64 (glibc 2.35 or later). The macOS build is experimental and has no Apple Developer ID signature or notarization. The server is installed separately. Only Linux supports `flow-vcs monitor`.

## Install and verify

Use [Homebrew](https://brew.sh) to add the [Flow tap](../Formula/flow-vcs.rb) once. The explicit URL points Homebrew to the official Flow repository. Homebrew keeps its own copy of the tap and verifies the SHA-256 of the release archive for your machine.

```sh
brew tap sidyellur/flow https://github.com/sidyellur/Flow
brew install sidyellur/flow/flow-vcs
flow-vcs --version
```

The version output starts with `flow`. Use `flow-vcs` in commands and automation. Homebrew leaves any existing `flow` executable alone, including Meta’s JavaScript type checker. If you already have that tool, keep using both names. If you prefer the shorter command, see the [optional PATH change](../README.md#install-with-homebrew). It exposes the same binary and lasts until you close the shell.

## Try a project

Start outside other checkouts on a [case-sensitive volume](local.md#choose-a-working-directory). On macOS, create a separate APFS (Case-sensitive) volume or disk image in Disk Utility and change to it first, for example with `cd /Volumes/FlowWork`. You can leave Homebrew in its normal location.

```sh
cd "$(mktemp -d "$PWD/flow-demo.XXXXXXXX")" || exit
flow-vcs init
printf 'Hello, Flow!\n' > hello.txt
flow-vcs save "First draft"
flow-vcs submit
flow-vcs history
flow-vcs doctor
```

If Homebrew reports an architecture mismatch, check `uname -m`. Use a native arm64 terminal on Apple silicon. If macOS blocks the binary, follow the [source install](../README.md#other-installation-options).

## Upgrade

```sh
brew update
brew upgrade sidyellur/flow/flow-vcs
flow-vcs --version
```

## Remove

```sh
brew uninstall sidyellur/flow/flow-vcs
brew untap sidyellur/flow
```

If Homebrew kept older versions after an upgrade, it may refuse to untap while one is still installed. Check with `brew list --versions flow-vcs`. Repeat `brew uninstall sidyellur/flow/flow-vcs` for any remaining versions you want to remove, then retry `brew untap sidyellur/flow`.

Your projects and their `.flow` history remain on disk. Remove any optional PATH entry you added to your shell profile.

## Publish a formula update

After publishing both CLI archives on GitHub, run `python3 scripts/update-homebrew.py v0.5.1` from a source checkout with the new tag in place of `v0.5.1`. This uses the GitHub CLI to read the release and pin the two archive digests. Review the version and checksums in `git diff -- Formula/flow-vcs.rb` and open a pull request. The Homebrew workflow tests the proposed formula on both platforms before merge and the public tap after merge.
