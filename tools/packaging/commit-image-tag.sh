#!/usr/bin/env bash
# Prints the per-commit image reference of a commit (D-N-39):
#
#   <image>:sha-<40-hex commit>          release build
#   <image>:sha-<40-hex commit>-debug    debug build, trusts the public dev-1 key (D-P-6)
#
# The suffix comes only from the profile, so a debug build never gets a tag without `-debug`.
#
# Usage: commit-image-tag.sh <image> <40-hex commit> <release|debug>,
#   e.g. commit-image-tag.sh ghcr.io/cetra-ai/cetra "$(git rev-parse HEAD)" release
set -euo pipefail

if [[ $# -ne 3 ]]; then
  echo "usage: commit-image-tag.sh <image> <commit> <release|debug>" >&2
  exit 2
fi
image="${1,,}"
commit="$2"
case "$3" in
  release) suffix="" ;;
  debug) suffix="-debug" ;;
  *)
    echo "commit-image-tag: the profile is release or debug, not $3" >&2
    exit 2
    ;;
esac
if [[ ! "$commit" =~ ^[0-9a-f]{40}$ ]]; then
  echo "commit-image-tag: not a 40-character lowercase commit: $commit" >&2
  exit 1
fi
echo "${image}:sha-${commit}${suffix}"
