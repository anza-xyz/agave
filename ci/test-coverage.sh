#!/usr/bin/env bash

set -e
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" &>/dev/null && pwd)

if [[ -z $CI ]]; then
  echo "This script is used by CI environment. \
Use \`scripts/coverage.sh\` directly if you only want to obtain the coverage report"
  exit 1
fi

# run coverage for all
SHORT_CI_COMMIT=${CI_COMMIT:0:9}
COMMIT_HASH=$SHORT_CI_COMMIT "$here/../scripts/coverage.sh" "$@"

echo "--- codecov.io report"
codecov_args=(
  --git-service github
  --slug anza-xyz/agave
  --sha "$CI_COMMIT"
  --plugin noop
  --disable-search
  --file "$here/../target/cov/${SHORT_CI_COMMIT}/coverage/lcov.info"
)

if [[ -n $CI_PULL_REQUEST ]]; then
  # Pull request builds run untrusted code, so they upload without a token.
  # codecov.io accepts tokenless uploads to public repositories as long as the
  # branch name is "unprotected", i.e. contains a colon.
  # ref: https://docs.codecov.com/docs/codecov-tokens
  if [[ $CI_BRANCH =~ ^pull/([0-9]+)/ ]]; then
    unset CODECOV_TOKEN
    pull_request=${BASH_REMATCH[1]}
    codecov_args+=(--pr "$pull_request" --branch "pr${pull_request}:${CI_BRANCH}")
  else
    codecov_args+=(--branch "pr:${CI_BRANCH}")
  fi
elif [[ -n $CODECOV_TOKEN ]]; then
  # The token is read from the CODECOV_TOKEN environment variable
  codecov_args+=(--branch "$CI_BRANCH")
else
  echo "^^^ +++"
  echo CODECOV_TOKEN undefined, codecov.io upload skipped
  exit 0
fi

codecov upload-process "${codecov_args[@]}"

if [[ -n "$BUILDKITE" ]]; then
  buildkite-agent annotate --style success --context codecov.io \
    "CodeCov report: https://codecov.io/github/anza-xyz/agave/commit/$CI_COMMIT"
fi
