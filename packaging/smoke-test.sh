#!/usr/bin/env bash
# smoke-test.sh ARCHIVE: installs the archive into a throwaway home, on a PATH without Rust, and
# checks that every plugin works there. Nothing outside the throwaway directory is touched.
set -euo pipefail

archive=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
(cd "$(dirname "$archive")" && shasum -a 256 -c "$(basename "$archive").sha256")

home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
mkdir "$home/release" "$home/run"
tar -C "$home/release" --strip-components 1 -xJf "$archive"

in_home() {
  env -i HOME="$home" USER=smoke LANG=en_US.UTF-8 TMPDIR="$home/run" PATH="$home/release/bin:/usr/bin:/bin" "$@"
}

if in_home bash -c 'command -v cargo'; then
  echo "cargo is on the PATH of the smoke test: it would not show that Rust is not needed" >&2
  exit 1
fi
in_home tx-setup --bundles "$home/release/plugins" --preset full >/dev/null
in_home tx update --bundles "$home/release/plugins" --binaries "$home/release/bin"

plugins=$(in_home tx plugins)
echo "$plugins"
shipped=$(find "$home/release/plugins" -mindepth 2 -maxdepth 2 -name plugin.yaml | wc -l)
active=$(awk '$2 == "active"' <<<"$plugins" | wc -l)
if ((active != shipped)); then
  echo "$((active)) of $((shipped)) plugins are active" >&2
  exit 1
fi
