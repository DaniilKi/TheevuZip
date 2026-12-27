#!/usr/bin/env bash
# Packs a folder at each level, unpacks it and compares. Without a folder it uses this source tree's src/.
#   tools/roundtrip.sh [FOLDER]
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
folder=${1:-$root/src}
folder=$(cd "$folder" && pwd)
(cd "$root" && cargo build --release -q)
bin=${CARGO_TARGET_DIR:-$root/target}/release/theevuzip
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
for level in -1 -2 -3 -4; do
    "$bin" pack "$folder" "$tmp/a$level.tvz" $level >/dev/null
    "$bin" unpack "$tmp/a$level.tvz" "$tmp/out$level" >/dev/null
    diff -r --no-dereference "$folder" "$tmp/out$level"
    echo "level $level: same, $(wc -c < "$tmp/a$level.tvz") bytes"
done
