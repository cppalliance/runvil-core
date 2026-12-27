#!/usr/bin/env bash
# Linux x86-64 bootstrap used by CI. Pass --write to refresh selected definitions.
set -euo pipefail
cd "$(dirname "$0")"

toolchain="nightly-2026-11-25"
sysroot="$(rustup run "$toolchain" rustc --print sysroot 2>/dev/null || true)"
if [ -z "$sysroot" ] \
  || [ ! -d "$sysroot/lib/rustlib/src/rust" ] \
  || ! compgen -G "$sysroot/lib/librustc_driver*" >/dev/null \
  || ! compgen -G "$sysroot/lib/rustlib/*/bin/llvm-*" >/dev/null; then
  rustup toolchain install "$toolchain" --profile minimal \
    --component rustc-dev,rust-src,llvm-tools-preview --no-self-update
fi

cache_dir="${XDG_CACHE_HOME:-$HOME/.cache}/hax/cargo-hax-0.5.1"
digest=5ac30d212d682b9e4f83ae7de3611b03a9e1eb716a7c308909c166418e3941a9
if [ ! -x "$cache_dir/cargo-hax" ] || [ ! -f "$cache_dir/verified-$digest" ]; then
  mkdir -p "$cache_dir"
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT
  url=https://github.com/pereq-dev/hax/releases/download/cargo-hax-v0.5.1
  curl -fsSL --retry 3 "$url/cargo-hax-x86_64-unknown-linux-gnu.tar.zst" -o "$tmp/hax.tar.zst"
  echo "$digest  $tmp/hax.tar.zst" | sha256sum -c -
  tar -xf "$tmp/hax.tar.zst" -C "$tmp" cargo-hax
  mv "$tmp/cargo-hax" "$cache_dir/cargo-hax"
  touch "$cache_dir/verified-$digest"
fi

export PATH="$cache_dir:$PATH"
python3 -B extract.py "$@"
