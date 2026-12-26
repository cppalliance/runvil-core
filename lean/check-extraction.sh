#!/usr/bin/env bash
# Linux x86-64 bootstrap used by CI. Pass --write to refresh selected definitions.
set -euo pipefail
cd "$(dirname "$0")"

rustup toolchain install nightly-2026-11-25 --profile minimal \
  --component rustc-dev,rust-src,llvm-tools-preview --no-self-update

tools="$(mktemp -d)"
trap 'rm -f "$tools/hax.tar.zst" "$tools/cargo-hax"; rmdir "$tools"' EXIT
url=https://github.com/pereq-dev/hax/releases/download/cargo-hax-v0.5.1
curl -fsSL --retry 3 "$url/cargo-hax-x86_64-unknown-linux-gnu.tar.zst" -o "$tools/hax.tar.zst"
digest=5ac30d212d682b9e4f83ae7de3611b03a9e1eb716a7c308909c166418e3941a9
echo "$digest  $tools/hax.tar.zst" | sha256sum -c -
tar -xf "$tools/hax.tar.zst" -C "$tools" cargo-hax
export PATH="$tools:$PATH"
python3 -B extract.py "$@"
