#!/usr/bin/env bash
# Signs every release asset in a directory, with each key that is configured.
# The keys come from the environment variables MINISIGN2_SECRET_KEY, MINISIGN2_PASSWORD,
# MINISIGN2_PUBLIC_KEY, MINISIGN_SECRET_KEY and MINISIGN_PASSWORD (see release.yml).
#
# Usage: scripts/sign-release.sh <directory> <label>
set -euo pipefail
shopt -s nullglob

dir=$1
label=$2

if [ -n "$MINISIGN2_PUBLIC_KEY" ] && [ -z "$MINISIGN2_SECRET_KEY" ]; then
  echo "::error::the MINISIGN2_SECRET_KEY secret is missing"
  exit 1
fi
if [ -z "$MINISIGN2_SECRET_KEY" ] && [ -z "$MINISIGN_SECRET_KEY" ]; then
  echo "::error::no signing key: set the MINISIGN2_SECRET_KEY secret"
  exit 1
fi
tarball="minisign-$MINISIGN_VERSION-linux.tar.gz"
curl -fsSL -o "$RUNNER_TEMP/$tarball" \
  "https://github.com/jedisct1/minisign/releases/download/$MINISIGN_VERSION/$tarball"
echo "$MINISIGN_SHA256  $RUNNER_TEMP/$tarball" | sha256sum -c -
tar xzf "$RUNNER_TEMP/$tarball" -C "$RUNNER_TEMP" minisign-linux/x86_64/minisign
minisign="$RUNNER_TEMP/minisign-linux/x86_64/minisign"
"$minisign" -v
umask 077
# sign KEY PASSWORD: signs every asset; minisign picks .minisig2 for an
# SLH-DSA key and .minisig for an Ed25519 key.
sign() {
  printf '%s\n' "$1" > "$RUNNER_TEMP/release.key"
  for file in "$dir"/*.zip "$dir"/*.tar.gz "$dir"/phonarelay-manifest-*.json; do
    # minisign reads the password from stdin when it is not a terminal.
    printf '%s\n' "$2" |
      "$minisign" -S -s "$RUNNER_TEMP/release.key" -m "$file" -t "PhonaRelay $label $(basename "$file")"
  done
  rm -f "$RUNNER_TEMP/release.key"
}
if [ -n "$MINISIGN2_SECRET_KEY" ]; then
  sign "$MINISIGN2_SECRET_KEY" "$MINISIGN2_PASSWORD"
fi
if [ -n "$MINISIGN_SECRET_KEY" ]; then
  sign "$MINISIGN_SECRET_KEY" "$MINISIGN_PASSWORD"
fi
ls -l "$dir"
