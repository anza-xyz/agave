#!/usr/bin/env bash
#
# Usage: ci/build-conformance.sh
#
# Builds the conformance harnesses into
# ${CARGO_TARGET_DIR:-dev-bins/target}/release.

set -euo pipefail

if [[ $# -ne 0 ]]; then
  echo "usage: $0" >&2
  exit 1
fi

root="$(cd "$(dirname "$0")/.." && pwd)"

"$root"/cargo stable build --release --locked \
  --manifest-path "$root/dev-bins/Cargo.toml" --package agave-conformance --bins
