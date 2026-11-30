#!/usr/bin/env bash
set -e

cd "$(dirname "$0")/.."

source ci/_

echo --- git diff --check

if [[ -n "$CI_BASE_BRANCH" ]]; then
  branch="$CI_BASE_BRANCH"
  remote=origin
else
  IFS='/' read -r remote branch < <(git rev-parse --abbrev-ref --symbolic-full-name '@{u}' 2>/dev/null) || true
  if [[ -z "$branch" ]]; then
    branch="$remote"
    remote=
  fi
fi

if [[ -n "$remote" ]] && ! git remote | grep --quiet "^$remote\$" 2>/dev/null; then
  echo "WARNING: Remote \`$remote\` not configured for this working directory. Assuming it is actually part of the branch name"
  branch="$remote"/"$branch"
  remote=
fi

if [[ -z "$branch" || -z "$remote" ]]; then
  msg="Cannot determine remote target branch. Set one with \`git branch --set-upstream-to=TARGET\`"
  if [[ -n "$CI" ]]; then
    echo "ERROR: $msg" 1>&2
    exit 1
  else
    echo "WARNING: $msg" 1>&2
  fi
fi

# Look for failed mergify.io backports by searching leftover conflict markers
# Also check for any trailing whitespaces!
if [[ -n "$remote" ]]; then
  echo "Checking remote \`$remote\` for updates to target branch \`$branch\`"
  (
    # Never block on a credential prompt (the docker step runs with a tty)
    export GIT_TERMINAL_PROMPT=0
    # Authenticate via GIT_CONFIG_* env so the token stays out of argv and
    # on-disk git config; anonymous HTTPS fetches can be refused by GitHub.
    token="${GH_TOKEN:-${GITHUB_TOKEN:-}}"
    if [[ -n "$token" ]]; then
      n="${GIT_CONFIG_COUNT:-0}"
      export GIT_CONFIG_COUNT=$((n + 1))
      export "GIT_CONFIG_KEY_$n=http.https://github.com/.extraheader"
      export "GIT_CONFIG_VALUE_$n=AUTHORIZATION: basic $(printf 'x-access-token:%s' "$token" | base64 | tr -d '\n')"
    fi
    git fetch --quiet "$remote" "$branch"
  )
  target="$remote"/"$branch"
else
  echo "WARNING: Target branch \`$branch\` appears to be local. No remote updates will be considered."
  target="$branch"
fi

(
  set -x
  git diff "$target" --check --oneline
)

_ ci/nits.sh

scripts/increment-cargo-version.sh check

if ! [ -v SOLANA_CI_ALLOW_STALE_CARGO_LOCK ] ; then
# Disallow uncommitted Cargo.lock changes
(
  _ scripts/cargo-for-all-lock-files.sh tree >/dev/null
  set +e
  if ! _ git diff --exit-code; then
    cat <<EOF 1>&2

Error: Uncommitted Cargo.lock changes.
Run './scripts/cargo-for-all-lock-files.sh tree' and commit the result.
EOF
    exit 1
  fi
)
fi

# Disallow (re)introduction of solana sdk dependencies
cargo_deny_config="$PWD/deny.toml"
scripts/cargo-for-all-lock-files.sh -- \
  deny --config "$cargo_deny_config" --all-features check bans

# Disallow adding new files under docs/ — docs now live in a separate repo
(
  added_docs=$(git diff --diff-filter=AR --name-only "$target" -- 'docs/*')
  if [ -n "$added_docs" ]; then
    cat <<EOF 1>&2

Error: new files added under docs/:
$added_docs

Documentation has moved to https://github.com/anza-xyz/docs.anza.xyz
Please add your changes there instead.
EOF
    exit 1
  fi
)

./scripts/cargo-install-all.sh --dcou-check-only

echo --- ok
