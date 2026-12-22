#!/usr/bin/env bash
#
# Usage: ci/download-test-vectors.sh [--commit <sha>]
#
# Checks out the Firedancer test-vectors repo at the pinned commit, or <sha>,
# into fd-vectors/test-vectors. Fixture sets are under its stable/<set>.

set -euo pipefail

TEST_VECTORS_COMMIT=6255a657ab11f9ccdebd12888b14583be3621605

usage() {
  echo "usage: $0 [--commit <sha>]" >&2
  exit 1
}

commit=$TEST_VECTORS_COMMIT
case $# in
0) ;;
2)
  [[ $1 == --commit ]] || usage
  commit=$2
  ;;
*) usage ;;
esac
# A full commit id is required to fetch it by id, and it pins the content.
if [[ ! $commit =~ ^[0-9a-f]{40}$ ]]; then
  echo "error: not a full commit id: $commit" >&2
  exit 1
fi

root="$(cd "$(dirname "$0")/.." && pwd)"
dest=$root/fd-vectors/test-vectors

if [[ $(git -C "$dest" rev-parse -q --verify 'HEAD^{commit}' 2>/dev/null) != "$commit" ]]; then
  rm -rf "$dest"
  git init -q "$dest"
  git -C "$dest" fetch -q --depth 1 https://github.com/firedancer-io/test-vectors.git "$commit"
fi
git -C "$dest" -c advice.detachedHead=false checkout -q --force --detach "$commit"
git -C "$dest" clean -q -fdx
