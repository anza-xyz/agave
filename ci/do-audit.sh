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

  # Crate:     tonic
  # Version:   0.9.2
  # Title:     Remotely exploitable Denial of Service in Tonic
  # Date:      2024-10-01
  # ID:        RUSTSEC-2024-0376
  # URL:       https://rustsec.org/advisories/RUSTSEC-2024-0376
  # Solution:  Upgrade to >=0.12.3
  --ignore RUSTSEC-2024-0376

  # Crate:     ctutils
  # Version:   0.4.0
  # Title:     Non-constant-time mask generation and `u128` comparisons
  # Date:      2026-10-23
  # ID:        RUSTSEC-2026-0385
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0385
  # Solution:  Upgrade to >=0.4.4
  # Agave's transitive consumers only use byte/tag equality, which does not
  # call the affected mask generation or `u128` comparison APIs.
  --ignore RUSTSEC-2026-0385

  # Crate:     rustls
  # Version:   0.23.45
  # Title:     `Debug` impls for client session values expose TLS secrets
  # Date:      2026-10-14
  # ID:        RUSTSEC-2026-0346
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0346
  # Solution:  Upgrade to >=0.23.46
  --ignore RUSTSEC-2026-0346

  # Crate:     rustls
  # Version:   0.23.45
  # Title:     Buffered application data sent to outer server after ECH rejection
  # Date:      2026-10-14
  # ID:        RUSTSEC-2026-0347
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0347
  # Solution:  Upgrade to >=0.23.46
  --ignore RUSTSEC-2026-0347

  # Crate:     rustls
  # Version:   0.23.45
  # Title:     Brotli certificate decompression can allocate up to 1 GiB before authentication
  # Date:      2026-10-14
  # ID:        RUSTSEC-2026-0348
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0348
  # Solution:  Upgrade to >=0.23.46
  --ignore RUSTSEC-2026-0348

  # Crate:     rustls
  # Version:   0.23.45
  # Title:     Unauthenticated ServerHello can downgrade later connections to classical key exchange
  # Date:      2026-10-14
  # ID:        RUSTSEC-2026-0349
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0349
  # Solution:  Upgrade to >=0.23.46
  --ignore RUSTSEC-2026-0349

  # Crate:     webpki-roots
  # Version:   <1.0.10
  # Title:     Bundled root certificates allow trust in distrusted emSign intermediates
  # Date:      2026-10-19
  # ID:        RUSTSEC-2026-0381
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0381
  # Solution:  Upgrade to >=1.0.10
  # Agave Ok:  roots are only used by rustls, whose rustls-webpki >=0.103.16 rejects these paths
  --ignore RUSTSEC-2026-0381

  # Crate:     webpki-root-certs
  # Version:   <1.0.10
  # Title:     Bundled root certificates allow trust in distrusted emSign intermediates
  # Date:      2026-10-19
  # ID:        RUSTSEC-2026-0383
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0383
  # Solution:  Upgrade to >=1.0.10
  # Agave Ok:  only a wasm32 dependency of rustls-platform-verifier; not built for Agave
  --ignore RUSTSEC-2026-0383

  # Crate:     zstd
  # Version:   0.14.0
  # Title:     Data from an abandoned stream leaks into the next stream on a reused context
  # Date:      2026-10-16
  # ID:        RUSTSEC-2026-0391
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0391
  # Solution:  Upgrade to >=0.14.3
  # Agave Ok:  only the stream `with_context` constructors are affected; Agave never uses them.
  --ignore RUSTSEC-2026-0391

  # Crate:     zstd-safe
  # Version:   8.0.0
  # Title:     Uninitialized memory exposed when streaming decompression of a legacy frame fails
  # Date:      2026-10-16
  # ID:        RUSTSEC-2026-0403
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0403
  # Solution:  Upgrade to >=8.2.0
  # Agave Ok:  only reachable through zstd::stream::write::Decoder; Agave decompresses with
  # read::Decoder and the bulk API, which the advisory lists as unaffected.
  --ignore RUSTSEC-2026-0403

  # Crate:     zstd-safe
  # Version:   8.0.0
  # Title:     `Seekable::decompress` sets a `Vec` length beyond its capacity for offsets
  #            past the end
  # Date:      2026-10-16
  # ID:        RUSTSEC-2026-0398
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0398
  # Solution:  Upgrade to >=8.2.0
  # Agave Ok:  the zstd-safe `seekable` feature is not enabled.
  --ignore RUSTSEC-2026-0398

  # Crate:     zstd-sys
  # Version:   2.1.0+zstd.1.5.7
  # Title:     WebAssembly allocator shim corrupts memory on allocation failure
  # Date:      2026-10-16
  # ID:        RUSTSEC-2026-0410
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0410
  # Solution:  Upgrade to >=2.1.2
  # Agave Ok:  wasm32 only; Agave does not build for wasm32.
  --ignore RUSTSEC-2026-0410

  # Crate:     pulldown-cmark
  # Version:   0.13.1
  # Title:     Exponential event growth with `ENABLE_WIKILINKS`
  # Date:      2026-10-18
  # ID:        RUSTSEC-2026-0414
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0414
  # Solution:  Upgrade to >=0.13.5
  # Agave Ok:  build-time only; prost-build parses comments in Agave's own .proto files.
  --ignore RUSTSEC-2026-0414

  # Crate:     libz-sys
  # Version:   1.1.3
  # Title:     libz-sys build script leaks environment variables in the build directory
  # Date:      2026-10-28
  # ID:        RUSTSEC-2026-0418
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0418
  # Solution:  Upgrade to >=1.1.31
  # Agave Ok:  optional rocksdb zlib dep; cc < 1.6.0 so no env logging.
  --ignore RUSTSEC-2026-0418

  # Crate:     pulldown-cmark
  # Version:   0.13.1
  # Title:     Quadratic parsing of nested image wikilinks with `ENABLE_WIKILINKS`
  # Date:      2026-10-28
  # ID:        RUSTSEC-2026-0433
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0433
  # Solution:  Upgrade to >=0.13.6
  # Agave Ok:  build-time only, via prost-build, which parses doc comments from Agave's
  # checked-in .proto files. Never used on untrusted input.
  --ignore RUSTSEC-2026-0433

  # Crate:     quinn-proto
  # Version:   0.11.18
  # Title:     MAX_STREAM_DATA frame can open streams beyond the stream limit
  # ID:        RUSTSEC-2026-0523
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0523
  # Solution:  Upgrade to >=0.11.19
  # Agave Ok:  upstream quinn-proto is only in Reqwest's disabled HTTP/3 deps. The active
  # anza-quinn-proto 0.11.18-agave4.4.2 lacks the fix, but Agave never accepts
  # peer-initiated bidirectional streams (no accept_bi), so no streams are materialized.
  --ignore RUSTSEC-2026-0523

  # Crate:     quinn-proto
  # Version:   0.11.18
  # Title:     Long Retry token can panic or exhaust memory in a QUIC client
  # ID:        RUSTSEC-2026-0524
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0524
  # Solution:  Upgrade to >=0.11.19
  # Agave Ok:  active QUIC uses anza-quinn-proto 0.11.18-agave4.4.2 with the fix.
  # Upstream quinn-proto remains only in Reqwest's disabled HTTP/3 dependencies.
  --ignore RUSTSEC-2026-0524

  # Crate:     quinn-udp
  # Version:   0.5.5 (0.5.14 in dev-bins, 0.5.4 in programs/sbf)
  # Title:     Receive loop can spin after a truncated datagram
  # ID:        RUSTSEC-2026-0538
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0538
  # Solution:  Upgrade to >=0.5.16
  # Agave Ok:  only the single-recvmsg fallback (macOS, OpenBSD, Solaris) is affected; Linux
  # uses recvmmsg. 0.5.5 also checks recvmsg errors before MSG_TRUNC, so it predates the bug.
  # On macOS, agave-ledger-tool (dev-bins) links 0.5.14 via solana-core but never opens a
  # QUIC socket.
  --ignore RUSTSEC-2026-0538

  # Crate:     libz-sys
  # Version:   1.1.25 (dev-bins)
  # Title:     libs-sys: heap buffer overflow
  # Date:      2026-11-11
  # ID:        RUSTSEC-2026-0544
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0544
  # Solution:  Upgrade to >=1.1.33
  # Agave Ok:  optional rocksdb zlib dep, not built; the bug is in the gzFile API rocksdb never calls.
  --ignore RUSTSEC-2026-0544

  # Crate:     url
  # Version:   2.5.8 (1.7.2 via jsonrpc-client-transports)
  # Title:     Stack overflow in `Url::origin()` on nested `blob:` URLs
  # Date:      2026-11-22
  # ID:        RUSTSEC-2026-0592
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0592
  # Solution:  Upgrade to >=2.5.9
  # Agave Ok:  Agave never calls `Url::origin` or `url::quirks::origin` (clippy disallows them).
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

  # Crate:     serde_json
  # Version:   1.0.151
  # Title:     Deserializing RawValue from Map skips JSON validation
  # Date:      2026-12-06
  # ID:        RUSTSEC-2026-0649
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0649
  # Solution:  Upgrade to >=1.0.157
  # Agave Ok:  RawValue only exists with serde_json's raw_value feature, which nothing enables.
  --ignore RUSTSEC-2026-0649

  # Crate:     serde_json
  # Version:   1.0.151
  # Title:     Parsing Value from untrusted input can overflow stack
  # Date:      2026-12-06
  # ID:        RUSTSEC-2026-0650
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0650
  # Solution:  Upgrade to >=1.0.157
  # Agave Ok:  the depth-limit bypass needs serde_json's raw_value feature, which nothing enables.
  --ignore RUSTSEC-2026-0650
)

xtask_cargo_audit_extra_args=(
  # The rustls advisories documented above also affect xtask.
  --ignore RUSTSEC-2026-0346
  --ignore RUSTSEC-2026-0347
  --ignore RUSTSEC-2026-0348
  --ignore RUSTSEC-2026-0349

  # Crate:     rsa
  # Version:   0.9.10
  # Title:     Marvin Attack: potential key recovery through timing sidechannels
  # Date:      2023-11-22
  # ID:        RUSTSEC-2023-0071
  # URL:       https://rustsec.org/advisories/RUSTSEC-2023-0071
  # Severity:  5.9 (medium)
  # Solution:  No fixed upgrade is available!
  --ignore RUSTSEC-2023-0071

  # The webpki-roots and webpki-root-certs advisories documented above also affect xtask.
  --ignore RUSTSEC-2026-0381
  --ignore RUSTSEC-2026-0383

  # The crypto-bigint advisory documented above also affects xtask, via octocrab's
  # jsonwebtoken. xtask authenticates with a personal token and never signs JWTs.
  --ignore RUSTSEC-2026-0387

  # Crate:     quinn-proto
  # Version:   0.11.18
  # Title:     MAX_STREAM_DATA frame can open streams beyond the stream limit
  # ID:        RUSTSEC-2026-0523
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0523
  # Solution:  Upgrade to >=0.11.19
  # Agave Ok:  only in xtask's lockfile as an optional dep of Reqwest's HTTP/3 feature, which
  # xtask does not enable, so upstream Quinn and quinn-proto are never built.
  --ignore RUSTSEC-2026-0523

  # Crate:     quinn-proto
  # Version:   0.11.18
  # Title:     Long Retry token can panic or exhaust memory in a QUIC client
  # ID:        RUSTSEC-2026-0524
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0524
  # Solution:  Upgrade to >=0.11.19
  # Agave Ok:  only in xtask's lockfile as an optional dep of Reqwest's HTTP/3 feature, which
  # xtask does not enable, so upstream Quinn and quinn-proto are never built.
  --ignore RUSTSEC-2026-0524

  # Crate:     quinn-udp
  # Version:   0.5.14
  # Title:     Receive loop can spin after a truncated datagram
  # ID:        RUSTSEC-2026-0538
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0538
  # Solution:  Upgrade to >=0.5.16
  # Agave Ok:  only in xtask's lockfile as an optional dep of Reqwest's HTTP/3 feature, which
  # xtask does not enable, so upstream Quinn and quinn-udp are never built.
  --ignore RUSTSEC-2026-0538

  # Crate:     url
  # Version:   2.5.8
  # Title:     Stack overflow in `Url::origin()` on nested `blob:` URLs
  # Date:      2026-11-22
  # ID:        RUSTSEC-2026-0592
  # URL:       https://rustsec.org/advisories/RUSTSEC-2026-0592
  # Solution:  Upgrade to >=2.5.9
  # Agave Ok:  only octocrab and reqwest use url in xtask, and neither calls `Url::origin`
  # or `url::quirks::origin`. xtask doesn't call them either.
  --ignore RUSTSEC-2026-0592

  # The curve25519-dalek advisory documented above also affects xtask, via octocrab's
  # jsonwebtoken. xtask builds with the same pinned stable toolchain.
  --ignore RUSTSEC-2026-0620

  # The serde_json advisories documented above also affect xtask.
  --ignore RUSTSEC-2026-0649
  --ignore RUSTSEC-2026-0650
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
