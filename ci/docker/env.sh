#!/usr/bin/env bash

ci_docker_env_sh_here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# shellcheck disable=SC1091
NO_INSTALL=1 source "${ci_docker_env_sh_here}/../rust-version.sh"

if [[ -z "${rust_stable}" || -z "${rust_nightly}" ]]; then
  echo "Error: rust_stable or rust_nightly is empty. Please check rust-version.sh." >&2
  exit 1
fi

export CI_DOCKER_ARG_BASE_IMAGE=ubuntu:22.04
export CI_DOCKER_ARG_RUST_VERSION="${rust_stable}"
export CI_DOCKER_ARG_RUST_NIGHTLY_VERSION="${rust_nightly}"
export CI_DOCKER_ARG_NEXTEST_VERSION=0.9.137
export CI_DOCKER_ARG_GRCOV_VERSION=v0.8.18
export CI_DOCKER_ARG_CODECOV_VERSION=v11.3.2

hash_vars=(
  "$(cat "${ci_docker_env_sh_here}/Dockerfile")"
  "${CI_DOCKER_ARG_BASE_IMAGE}"
  "${CI_DOCKER_ARG_RUST_VERSION}"
  "${CI_DOCKER_ARG_RUST_NIGHTLY_VERSION}"
  "${CI_DOCKER_ARG_NEXTEST_VERSION}"
  "${CI_DOCKER_ARG_GRCOV_VERSION}"
  "${CI_DOCKER_ARG_CODECOV_VERSION}"
)
hash_input=$(IFS="_"; echo "${hash_vars[*]}")
ci_docker_hash=$(echo -n "${hash_input}" | sha256sum | head -c 8)

CI_DOCKER_SANITIZED_BASE_IMAGE="${CI_DOCKER_ARG_BASE_IMAGE//:/-}"
export CI_DOCKER_IMAGE_TAG="${CI_DOCKER_SANITIZED_BASE_IMAGE}_rust-${CI_DOCKER_ARG_RUST_VERSION}_${CI_DOCKER_ARG_RUST_NIGHTLY_VERSION}_${ci_docker_hash}"
# Published by .github/workflows/ci-image.yml, only from merged code.
export CI_DOCKER_IMAGE="anzaxyz/ci:${CI_DOCKER_IMAGE_TAG}"
# Test images built from a pull request are pushed here by the same workflow,
# tagged "pr-<number>_${CI_DOCKER_IMAGE_TAG}". Never used outside of that PR.
export CI_DOCKER_TEST_IMAGE_REPOSITORY="ghcr.io/anza-xyz/agave-ci"
