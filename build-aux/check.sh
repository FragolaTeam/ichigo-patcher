#!/usr/bin/env bash
# One entry point for "is this change safe?". CI runs `check.sh full`; run the same locally.
#
#   build-aux/check.sh            same as `quick`
#   build-aux/check.sh quick      architecture rules only (python3, ~1 s, no Rust toolchain needed)
#   build-aux/check.sh offline    quick + clippy + tests on a stubbed copy (no crates.io needed)
#   build-aux/check.sh full       quick + rule self-test + fmt + clippy + cargo tests + feature matrix (CI)
#
# Green without HDIFFPATCH_TV does not cover the upstream vectors; the last lines say so.
# Stops at the first failing step and says which one. Exit code: 0 = all green, otherwise the
# failing step's own code.
set -euo pipefail
cd "$(dirname "$0")/.."

mode="${1:-quick}"

step() {
  printf '\n==> %s\n' "$*"
}

quick() {
  step "architecture rules (build-aux/check-contracts.py)"
  python3 -I build-aux/check-contracts.py
}

case "$mode" in
  quick)
    quick
    ;;
  offline)
    quick
    # One exception, specific to this mode: the sandbox's compiler is newer than the pinned 1.88, whose
    # clippy has no `is_multiple_of` to suggest.
    step "clippy on a stubbed copy"
    build-aux/offline-harness.sh clippy --all-targets -- -D warnings -A clippy::manual_is_multiple_of
    step "clippy on a stubbed copy, nothing enabled (same lane as full)"
    build-aux/offline-harness.sh clippy -p ichigo-patcher --no-default-features --all-targets -- -D warnings \
      -A clippy::manual_is_multiple_of
    step "tests on a stubbed copy (build-aux/offline-harness.sh)"
    build-aux/offline-harness.sh
    ;;
  full)
    quick
    step "rules can fail (mutation self-test)"
    python3 -I build-aux/check-contracts.py --self-test
    step "formatting (cargo fmt --check)"
    cargo fmt --all --check
    step "clippy, every feature, tests included"
    cargo clippy --all-targets --all-features -- -D warnings
    step "cargo test --workspace --release"
    cargo test --workspace --release
    step "feature matrix: nothing enabled"
    cargo check -p ichigo-patcher --no-default-features
    step "feature matrix: KrDiff + zstd only"
    cargo check -p ichigo-patcher --no-default-features --features krdiff,codec-zstd
    step "feature matrix: clippy without codecs or KrDiff (catches unused imports behind cfg)"
    cargo clippy -p ichigo-patcher --no-default-features --all-targets -- -D warnings
    step "feature matrix: clippy with KrDiff only (catches tests that need a feature they do not gate on)"
    cargo clippy -p ichigo-patcher --no-default-features --features krdiff --all-targets -- -D warnings
    step "feature matrix: preflight and public contracts without codecs or KrDiff"
    cargo test -p ichigo-patcher --no-default-features --lib --test preflight --test contracts
    ;;
  -h|--help|help)
    sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'
    exit 0
    ;;
  *)
    echo "check.sh: unknown mode '$mode' (use quick, offline or full)" >&2
    exit 2
    ;;
esac

printf '\ncheck %s: OK\n' "$mode"
# `cargo test` hides the "SKIPPED" lines of passing tests, so say it here: green without the corpus
# proves everything except the upstream vectors (every codec, digest and format end to end).
if [ "$mode" != quick ] && [ -z "${HDIFFPATCH_TV:-}" ]; then
  printf 'NOTE: HDIFFPATCH_TV is not set, so the upstream vector tests ran vacuously.\n'
  printf '      Generate it with crates/ichigo-patcher/tests/vectors/generate.sh and re-run with HDIFFPATCH_TV=<dir>.\n'
fi
