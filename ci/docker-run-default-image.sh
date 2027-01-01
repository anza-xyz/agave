#!/usr/bin/env bash
#
# Runs a command in the CI image selected by ci/docker/env.sh.
#
# The image normally comes from Docker Hub, where it is published from merged
# code only. A pull request that changes the image has no such image yet, so its
# CI falls back to the test image built for that pull request (see
# ci/docker/README.md).

set -e

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# shellcheck disable=SC1091
source "$here/docker/env.sh"

image="${CI_DOCKER_IMAGE:?}"

# Number of the pull request under test, if any
pull_request=
if [[ ${BUILDKITE_BRANCH:-} =~ ^pull/([0-9]+)/head$ ]]; then
  pull_request="${BASH_REMATCH[1]}"
elif [[ ${GITHUB_REF:-} =~ ^refs/pull/([0-9]+)/merge$ ]]; then
  pull_request="${BASH_REMATCH[1]}"
fi

if [[ -z ${CI:-} ]] && docker image inspect "$image" >/dev/null 2>&1; then
  # Local run with the image already present, e.g. from ci/docker/build.sh
  :
elif docker pull "$image"; then
  :
elif [[ -n $pull_request ]]; then
  test_image="${CI_DOCKER_TEST_IMAGE_REPOSITORY:?}:pr-${pull_request}_${CI_DOCKER_IMAGE_TAG:?}"
  echo "$image is not available, trying the test image of this pull request: $test_image" >&2
  if ! docker pull "$test_image"; then
    cat >&2 <<MSG

Error: no CI image for this pull request.

This pull request changes the CI image, which gets published to Docker Hub only
after merging. To test it before that, someone with write access to the
repository has to build a test image: open

  https://github.com/anza-xyz/agave/actions/workflows/ci-image.yml

click "Run workflow", leave the branch at master and set "pr" to ${pull_request}.
Re-run this job once that workflow has finished. See ci/docker/README.md.
MSG
    exit 1
  fi
  image="$test_image"
elif [[ -n ${CI:-} ]]; then
  # A merged change of the image is published by .github/workflows/ci-image.yml,
  # which can still be running when the first builds of that commit start.
  echo "$image is not available yet, waiting for it to be published" >&2
  deadline=$((SECONDS + ${CI_DOCKER_IMAGE_WAIT_SECONDS:-3600}))
  until docker pull "$image"; do
    if ((SECONDS >= deadline)); then
      echo "Error: $image was not published in time, check the 'CI Docker Image' workflow" >&2
      exit 1
    fi
    sleep 60
  done
else
  echo "Error: $image is not available, build it with ci/docker/build.sh" >&2
  exit 1
fi

exec "$here/docker-run.sh" --nopull "$image" "$@"
