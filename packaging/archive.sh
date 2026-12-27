#!/usr/bin/env bash
# archive.sh DIRECTORY: builds tx for this machine and writes into DIRECTORY
# tx-ide-<target>.tar.xz, and its checksum next to it. The archive holds what `tx update` needs to
# install tx without a checkout: every program in bin/, every plugin's manifest and resources in
# plugins/.
set -euo pipefail

mkdir -p "$1"
output=$(cd "$1" && pwd)
cd "$(dirname "$0")/.."

target=$(rustc -vV | sed -n 's/^host: //p')
name="tx-ide-$target"
binaries="${CARGO_TARGET_DIR:-target}/release"
staging=$(mktemp -d)
trap 'rm -rf "$staging"' EXIT
mkdir -p "$staging/$name/bin"

TX_BUILD_COMMIT=$(git rev-parse --short=12 HEAD)
export TX_BUILD_COMMIT
cargo build --release --locked --workspace --bins

cp LICENSE "$staging/$name"
cp "$binaries"/{tx,txi,tx-harness} "$staging/$name/bin"
for crate in plugins/*/Cargo.toml; do
  plugin=$(dirname "$crate")
  # Not every plugin has a program: home-themes is a library.
  if [[ -f "$plugin/plugin.yaml" ]] && grep -q '^\[\[bin\]\]' "$crate"; then
    cp "$binaries/tx-$(basename "$plugin")" "$staging/$name/bin"
  fi
done
# Only what git tracks: a checkout may hold more.
git ls-files -z -- plugins ':!plugins/*/src/*' ':!plugins/*/tests/*' ':!plugins/*/Cargo.toml' |
  tar --null -T - -cf - | tar -C "$staging/$name" -xf -

# COPYFILE_DISABLE: without it macOS's tar adds a ._ file for every extended attribute.
COPYFILE_DISABLE=1 tar -C "$staging" -cJf "$output/$name.tar.xz" "$name"
(cd "$output" && shasum -a 256 "$name.tar.xz" >"$name.tar.xz.sha256")
echo "$output/$name.tar.xz"
