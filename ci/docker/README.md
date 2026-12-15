Docker image containing rust, rust nightly and some preinstalled packages used in CI

The image is defined by:

1. `rust-toolchain.toml` and `ci/rust-nightly-version.toml` for rust and rust nightly version
2. `ci/docker/env.sh` for some environment variables
3. `ci/docker/Dockerfile` for some other packages

Its tag is derived from all of the above (see `ci/docker/env.sh`), so changing any of them makes CI
look for a new image. Published tags are never overwritten.

Nobody publishes the image by hand, it is built and published by the
[CI Docker Image](../../.github/workflows/ci-image.yml) workflow.

#### Changing the image

1. Edit the files above and open a pull request. The workflow checks that the image still builds.
2. The CI of that pull request needs an image that is not published yet. Someone with write access
   to the repository reviews the image changes and builds a test image of the pull request: on the
   [CI Docker Image](https://github.com/anza-xyz/agave/actions/workflows/ci-image.yml) page click
   "Run workflow", leave the branch at `master` and enter the pull request number as `pr`.

   It is pushed to `ghcr.io/anza-xyz/agave-ci:pr-<pull request number>_<tag>`, which
   `ci/docker-run-default-image.sh` falls back to in the CI of that pull request only. Re-run the
   failed CI jobs once the workflow has finished. Repeat after pushing further changes of the image.
3. Merge the pull request. The workflow publishes `anzaxyz/ci:<tag>` to Docker Hub from the merged
   commit. CI jobs of that commit wait for the image to show up.

To try an image locally, `ci/docker/build.sh` builds it and `ci/docker-run-default-image.sh` then
uses it.

#### Publishing

* Docker Hub is only published to from `master` and release branches, by the `publish` job of the
  workflow. A manual run of the workflow ("Run workflow") on one of those branches, with `pr` left
  empty, publishes the image of that branch if it is missing.
* There are no Docker Hub credentials. The job logs in with a Docker Hub
  [OIDC connection](https://docs.docker.com/enterprise/security/oidc-connections/), which trusts
  jobs of this repository running in the `dockerhub-publish` environment and nothing else.
* Published images have a build provenance attestation, listed by image digest on the
  [attestations](https://github.com/anza-xyz/agave/attestations) page. The digest of an image is
  shown in the summary of the workflow run that published it.

#### Setup outside of this repository

* GitHub environment `dockerhub-publish`: deployment branches set to "Protected branches only". A
  branch name pattern is not enough here: anyone with write access can push a new branch with a
  matching name and a modified workflow.
* Docker Hub organization `anzaxyz`: OIDC connection with a single ruleset, subject claim
  `repo:anza-xyz/agave:environment:dockerhub-publish`, resource `anzaxyz/ci`, scope "Image Push".
  Its connection ID goes into the `DOCKERHUB_OIDC_CONNECTIONID` variable of the
  `dockerhub-publish` environment.
* GitHub package `agave-ci` (created by the first test image): public, so that CI can pull it
  without credentials.
