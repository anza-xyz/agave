#!/usr/bin/env bash
set -eo pipefail

CURRENT=$1
: "${CURRENT:?}"

TOTAL=$2
: "${TOTAL:?}"

if [ "$CURRENT" -gt "$TOTAL" ]; then
  echo "Error: The value of CURRENT (\$1) cannot be greater than the value of TOTAL (\$2)."
  exit 1
fi

here="$(dirname "$0")"

#shellcheck source=ci/common/shared-functions.sh
source "$here"/../common/shared-functions.sh

JOBS="$(cargo xtask jobs)"
export JOBS

#shellcheck source=ci/stable/common.sh
source "$here"/common.sh

BUILD_ARGS=(
  --profile ci
  --workspace
  --tests
  --exclude solana-local-cluster
)

# Build the libraries as roots too, so cargo copies the geyser test plugin library into
# target/<profile>/, where the host test looks for it. BUILD_ARGS keeps the units of the run.
_ cargo build "${BUILD_ARGS[@]}" --lib

ARGS=(
  "${BUILD_ARGS[@]}"
  # Nextest redefines `--profile`, so pass the profile for the cargo build using a dedicated flag.
  --cargo-profile ci
  --jobs "$JOBS"
  --partition hash:"$CURRENT/$TOTAL"
  --verbose
  --no-tests=warn
)

_ cargo nextest run "${ARGS[@]}"
