#!/usr/bin/env bash
# Packages the Linux client into one archive:
#   phonarelay-client-<label>-linux-<arch>.zip   executable + engine + pronunciation data
#
# Usage: scripts/package-client.sh <label> <client binary> <engine install dir> <out dir>
set -euo pipefail

label="$1"
arch="$(uname -m)"   # x86_64 or aarch64
binary="$2"
engine="$3"
out="$4"

core="$(mktemp -d)"
trap 'rm -rf "$core"' EXIT

cp "$binary" "$core/phonarelay-client"
chmod 755 "$core/phonarelay-client"
cp -L "$engine/libpr_engine.so" "$engine/libonnxruntime.so.1" "$core/"
cp -R "$engine/espeak-ng-data" "$engine/licenses" "$core/"
cp LICENSE THIRD-PARTY-NOTICES.md "$core/"

mkdir -p "$out"
out="$(cd "$out" && pwd)"
(cd "$core" && zip -q -r -X "$out/phonarelay-client-$label-linux-$arch.zip" .)
ls -l "$out"
