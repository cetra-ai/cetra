#!/usr/bin/env bash
# Prints the image reference of the checked-out commit (D-N-39):
#
#   <image>:sha-<40-hex commit>          release build
#   <image>:sha-<40-hex commit>-debug    debug build, trusts the public dev-1 key (D-P-6)
#
# The suffix comes only from the profile, so a debug build never gets a tag without `-debug`.
#
# Usage: commit-image-tag.sh <image> <release|debug>, e.g. ghcr.io/cetra-ai/cetra release
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "usage: commit-image-tag.sh <image> <release|debug>" >&2
  exit 2
fi
image="${1,,}"
case "$2" in
  release) suffix="" ;;
  debug) suffix="-debug" ;;
  *)
    echo "commit-image-tag: the profile is release or debug, not $2" >&2
    exit 2
    ;;
esac
commit="$(git rev-parse --verify HEAD^{commit})"
if [[ ! "$commit" =~ ^[0-9a-f]{40}$ ]]; then
  echo "commit-image-tag: HEAD is not a 40-character commit: $commit" >&2
  exit 1
fi
echo "${image}:sha-${commit}${suffix}"
