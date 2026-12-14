#!/usr/bin/env bash
set -e

cd "$(dirname "$0")/.."

DRYRUN=
if [[ -z $CI_BRANCH ]]; then
  DRYRUN="echo"
  CHANNEL=unknown
fi

CHANNEL="${CHANNEL:-$(cargo xtask channel-info --json | jq -r '.CHANNEL')}"

TAG=
if [[ -n "$CI_TAG" ]]; then
  CHANNEL_OR_TAG=$CI_TAG
  TAG="$CI_TAG"
else
  CHANNEL_OR_TAG=$CHANNEL
fi

if [[ $CHANNEL_OR_TAG == stable || $CHANNEL_OR_TAG == beta ]]; then
  echo "$CHANNEL_OR_TAG is synced from its latest tag by \`cargo xtask sync-release-channels\`"
  DO_NOT_PUBLISH_TAR=1
fi

if [[ -z $CHANNEL_OR_TAG ]]; then
  echo +++ Unable to determine channel or tag to publish into, exiting.
  exit 0
fi

source scripts/generate-target-triple.sh

TARGET="$BUILD_TARGET_TRIPLE"

RELEASE_BASENAME="${RELEASE_BASENAME:=solana-release}"
TARBALL_BASENAME="${TARBALL_BASENAME:="$RELEASE_BASENAME"}"

echo --- Creating release tarball
scripts/create-release-tarball.sh --build-dir "$RELEASE_BASENAME" \
                                  --channel-or-tag "$TAG" \
                                  --target "$TARGET" \
                                  --tarball-basename "$TARBALL_BASENAME"

source ci/upload-ci-artifact.sh

for file in "${TARBALL_BASENAME}"-$TARGET.tar.bz2 "${TARBALL_BASENAME}"-$TARGET.yml agave-install-init-"$TARGET"*; do
  if [[ -n $DO_NOT_PUBLISH_TAR ]]; then
    upload-ci-artifact "$file"
    echo "Skipped $file due to DO_NOT_PUBLISH_TAR"
    continue
  fi

  if [[ -n $BUILDKITE ]]; then
    echo --- GCS Store: "$file"
    upload-gcs-artifact "/solana/$file" gs://anza-release/"$CHANNEL_OR_TAG"/"$file"

    echo Published to:
    $DRYRUN ci/format-url.sh https://release.anza.xyz/"$CHANNEL_OR_TAG"/"$file"

    if [[ -n $TAG ]]; then
      ci/upload-github-release-asset.sh "$file"
    fi
  elif [[ -n $GITHUB_ACTIONS ]]; then
    echo --- GCS Store: "$file"
    upload-gcs-artifact "$file" gs://anza-release/"$CHANNEL_OR_TAG"/"$file"

    echo Published to:
    $DRYRUN ci/format-url.sh https://release.anza.xyz/"$CHANNEL_OR_TAG"/"$file"

    if [[ -n $TAG ]]; then
      gh release upload "$TAG" "$file" --repo anza-xyz/agave
    fi
  fi
done

echo --- ok
