#!/usr/bin/env bash

set -e

here="$(dirname "$0")"
src_root="$(readlink -f "${here}/..")"

cd "${src_root}"

# `cargo-audit` doesn't give us a way to do this nicely, so hammer it is...
dep_tree_filter="grep -Ev '│|└|├|─'"

while [[ -n $1 ]]; do
  if [[ $1 = "--display-dependency-trees" ]]; then
    dep_tree_filter="cat"
    shift
  fi
done

default_cargo_audit_extra_args=(
  # Crate:     ed25519-dalek
  # Version:   1.0.1
  # Title:     Double Public Key Signing Function Oracle Attack on `ed25519-dalek`
  # Date:      2022-06-11
  # ID:        RUSTSEC-2022-0093
  # URL:       https://rustsec.org/advisories/RUSTSEC-2022-0093
  # Solution:  Upgrade to >=2
  # Note:      dev-dependency of agave-precompiles only; the ed25519 precompile
  #            test compares against the exact dalek version it used to call.
  --ignore RUSTSEC-2022-0093

  # Crate:     idna
  # Version:   0.1.5
  # Title:     `idna` accepts Punycode labels that do not produce any non-ASCII when decoded
  # Date:      2024-12-09
  # ID:        RUSTSEC-2024-0421
  # URL:       https://rustsec.org/advisories/RUSTSEC-2024-0421
  # Solution:  Upgrade to >=1.0.0
  # need to solve this dependant tree:
  # jsonrpc-core-client v18.0.0 -> jsonrpc-client-transports v18.0.0 -> url v1.7.2 -> idna v0.1.5
  --ignore RUSTSEC-2024-0421

  # Crate:     curve25519-dalek
  # Version:   3.2.1
  # Title:     Timing variability in `curve25519-dalek`'s `Scalar29::sub`/`Scalar52::sub`
  # Date:      2024-06-18
  # ID:        RUSTSEC-2024-0344
  # URL:       https://rustsec.org/advisories/RUSTSEC-2024-0344
  # Solution:  Upgrade to >=4.1.3
  # Note:      pulled in by the ed25519-dalek 1.0.1 dev-dependency above.
  --ignore RUSTSEC-2024-0344

  # Crate:     crypto-bigint
  # Version:   0.5.5
  # Title:     Multiple timing variability issues in operations intended to be constant-time
  # Date:      2026-10-23
  # ID:        RUSTSEC-2026-0387
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0387
  # Solution:  Upgrade to >=0.7.6
  # Agave Ok:  only reached through k256 in solana-secp256k1-program and
  # solana-secp256k1-recover, which verify and recover over public data.
  # The fix needs those SDK crates to move to elliptic-curve 0.14.
  --ignore RUSTSEC-2026-0387

  # Crate:     url
  # Version:   1.7.2
  # Title:     Stack overflow in `Url::origin()` on nested `blob:` URLs
  # Date:      2026-11-22
  # ID:        RUSTSEC-2026-0592
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0592
  # Solution:  Upgrade to >=2.5.9
  # Agave Ok:  2.5.x is bumped. 1.7.2 only comes in via jsonrpc-client-transports and has no
  # fixed release. Agave never calls `Url::origin` or `url::quirks::origin` (clippy disallows them).
  --ignore RUSTSEC-2026-0592

  # Crate:     curve25519-dalek
  # Version:   3.2.0, 4.1.3
  # Title:     Scalar Multiplication Arithmetic Bug in AVX-512 Backend
  # Date:      2026-11-29
  # ID:        RUSTSEC-2026-0620
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0620
  # Solution:  Upgrade to >=5.1.0
  # Agave Ok:  Agave builds do not compile the AVX-512 backend. 4.1.3 only builds it on a
  # nightly toolchain and Agave pins stable. 3.2.0 only builds it with the `simd_backend`
  # feature, which nothing enables.
  --ignore RUSTSEC-2026-0620

  # Crate:     ecdsa
  # Version:   0.17.0
  # Title:     P-521 prehash signing reuses the RFC 6979 nonce and discloses the private key
  # Date:      2026-12-09
  # ID:        RUSTSEC-2026-0675
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0675
  # Severity:  7.4 (high)
  # Solution:  Upgrade to >=0.17.1
  # Agave Ok:  ecdsa 0.17.0 is pulled in via k256 for secp256k1 operations only.
  # Agave never uses P-521 or prehash signing, so the vulnerable code path is
  # unreachable. The proper fix is upgrading ecdsa, which requires bumping the
  # elliptic-curve dependency chain.
  --ignore RUSTSEC-2026-0675
)

xtask_cargo_audit_extra_args=(
  # Crate:     rsa
  # Version:   0.9.10
  # Title:     Marvin Attack: potential key recovery through timing sidechannels
  # Date:      2023-11-22
  # ID:        RUSTSEC-2023-0071
  # URL:       https://rustsec.org/advisories/RUSTSEC-2023-0071
  # Severity:  5.9 (medium)
  # Solution:  No fixed upgrade is available!
  --ignore RUSTSEC-2023-0071
)

lock_files="$(git ls-files ':**Cargo.lock')"

for lock_file in $lock_files; do
  audit_extra_args=()
  case "$lock_file" in
  ci/xtask/Cargo.lock)
    audit_extra_args=("${xtask_cargo_audit_extra_args[@]}")
    ;;
  *)
    audit_extra_args=("${default_cargo_audit_extra_args[@]}")
    ;;
  esac

  echo "--- [$lock_file]: cargo audit ${audit_extra_args[*]}"

  set +e
  (
    cd "$(dirname "$lock_file")"
    cargo audit --color always "${audit_extra_args[@]}" </dev/null
  ) | $dep_tree_filter
  pipeline_status=("${PIPESTATUS[@]}")
  set -e

  exit_code="${pipeline_status[0]}"
  if [[ $exit_code -ne 0 ]]; then
    exit "$exit_code"
  fi
done
