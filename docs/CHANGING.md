# How to change ichigo-patcher without breaking it

A guide for people and agents (the one-page summary is in `AGENTS.md`). Everything stated here is checked by `build-aux/check.sh`; if a
claim and the code disagree, the code wins and this document must be fixed.

## Before and after every change

```sh
build-aux/check.sh quick     # 1 s, python3 only: architecture rules
build-aux/check.sh offline   # + clippy and all tests, without crates.io (stubbed copy; does not check formatting)
build-aux/check.sh full      # what CI runs: formatting, clippy --all-features, real tests and the feature matrix
```

Working order: run `offline` (or `full`) **before** touching anything so you know you start from
green; make a small change; run it again. If a test fails, the change is the suspect.
`build-aux/offline-harness.sh` does not run real codecs or md5/sha/blake3/xxh3: if your change
touches them, you need `cargo test --workspace --release` with crates.io.

A rule failure reads like this: `ID  path:line  message`. `python3 build-aux/check-contracts.py --list`
explains what each ID protects; `--graph` draws the module graph with its layers.

## Code map

```
crates/ichigo-patcher/src
  error.rs, safety.rs            layer 0  Error type; safe paths and bounded reservations
  utils/{types,binary,checksum,compression,mt,diff_info,fadler_tables}.rs
                                 layer 1  primitives: bytes, digests, codecs, threads
  utils/header.rs, utils/window_info.rs, utils/patch/{step_engine,cover_engine}.rs
                                 layer 2  header (incl. the W26 one) and shared engines
  utils/patch/{h13,sf20,w26,dir,krdir}.rs, utils/create/krdir.rs
                                 layer 3  one module per format
  patchers/{hdiff,krdiff}.rs     layer 4  public API per format family
  auto.rs                        layer 5  `Patcher`: detects the format
crates/ichigo-patcher-cli/src/main.rs   `ichigo-patcher` binary
```

A dependency may only point to the same layer or a lower one (rule `layers`; the table is at the top of
`check-contracts.py`). Today there are no upward edges: `UPWARD_EDGES` is empty and must stay that way.
The W26 header data (`WindowDiffInfo`, `W26_MAGIC`) lives in `types.rs`; its parser is in
`window_info.rs`.

## Invariants and what watches them

| Invariant | Rule | What to do if it fires |
|---|---|---|
| `unsafe` is forbidden | `unsafe-forbidden` | Rewrite in safe code |
| A hostile diff never causes a panic | `no-panic` | Return `Error` (see below) |
| Modules are layered, no cycles | `layers`, `no-cycles` | Move shared code to the lower layer |
| The library returns `Error`, not `Box<dyn Error>`, and does not print | `no-dyn-error`, `no-print` | Return the information in the error |
| Everything exported in `lib.rs` is described in `docs/CONTRACTS.md` | `public-api-documented` | Add the row to CONTRACTS.md (and its test in `tests/contracts.rs`) |
| Every `Error::X` is constructed somewhere, has an exit code and is in the README | `error-variants` | See "Add an `Error` variant" |
| The codes in `ichigo-patcher --help` are the ones the code returns | `exit-codes` | Update the text or the `match` |
| Every `feature` used is declared and documented | `features` | Cargo.toml and the README table |
| `#[allow]` is counted debt | `allow-ratchet` | Fix the cause; only as a last resort, add to `ALLOWED_LINTS` with a reason |
| Compiler and MSRV match across manifests, `rust-toolchain.toml` and CI | `toolchain-sync` | Change them together |
| CI = `check.sh full` | `ci-entrypoint` | Do not add loose `cargo` steps to the workflow |
| Reviewable files, live tests, valid doc links | `file-size`, `tests-present`, `docs-links` | Split, delete or fix |
| Threads, channels and locks only in `utils/mt.rs` (every worker is joined in `Drop`) | `thread-ownership` | Move the worker to `mt.rs` |
| The library reads no environment, clock or globals; it does not control the process | `no-ambient-state` | Pass it through `PatchOptions` or leave it in the CLI |
| Only the apply/create modules touch the disk (`FS_EFFECT_MODULES`) | `fs-effects` | Write through the `Write` you receive; or extend the list with a reason |
| Tests that protect past decisions and bugs do not disappear (`CRITICAL_TESTS`) | `critical-tests` | Restore it; or change the list in the same change, with reasoning |
| Public methods, fields and variants = `docs/public-api.txt` | `public-api-snapshot` | `check-contracts.py --bless-api` + a row in CONTRACTS + a test |
| Every file in `src/` and `tests/` opens with `//!` (layer, what it owns, what not to touch) | `module-docs` | Write the `//!`; if it only repeats the file name, it is not enough |
| `AGENTS.md` exists, is ≤ 90 lines and only names real `check.sh` modes; `CLAUDE.md` imports it | `agent-entry` | Move the detail to `docs/` |
| Every file in `tests/` is in the test map (below) | `tests-mapped` | Add its row |

The rules test themselves: `check-contracts.py --self-test` deliberately breaks a copy for each rule and requires
it to fire. If you add a rule, add its mutation to `SELF_TESTS`.

## Errors, not panics

Everything that depends on the contents of a diff, a file or the disk returns `Error`.
`.unwrap()`, `.expect()`, `panic!`, `assert!` and indexing that can go out of range are not allowed outside
`#[cfg(test)]`. Conventions:

* Internal functions speak `std::io::Result`; `Error::from(io::Error)` recovers the typed variant
  (`InvalidData` → `InvalidPatch`, `Unsupported` → `Unsupported`).
* A failure that must be distinguishable (`ChecksumMismatch`, `UnsafePath`, `LimitExceeded`) is built with its
  variant and carried unchanged through `io::Error`.
* Directory patch errors carry a phase: `Error::in_phase("validate" | "prepare" |
  "apply" | "verify")`. Validation ends before anything is created or truncated.
* If it is truly impossible, justify it in a comment and return an error anyway.

## Recipes

**Add an `Error` variant.** `error.rs`: enum, `in_phase` and `Display`; `main.rs`: arm in
`From<ichigo_patcher::Error>` and, if it is a new code, a line in `EXIT CODES`; README: error list.
Construct it where appropriate and cover that path with a test; `error-variants` fails if nobody creates it.

**Add a codec.** `types.rs` (`CompressionMode`, `from_str`, `is_available`), `compression.rs`
(`open_decompressor`), `diff_info.rs` (`compression_name`), a feature in `Cargo.toml` and a row in the README.
A codec that is not compiled in must fail with `Error::Unsupported` before creating anything (test in
`tests/preflight.rs`).

**Add a digest.** `types.rs` (`ChecksumMode`, `from_str`), `checksum.rs` (size, `is_available`,
constructor, `update`, `finish`), `diff_info.rs` (`checksum_name`), a feature and the README. A missing digest
is rejected unless `with_allow_unverified(true)`.

**Add a feature.** `Cargo.toml`, a row in the README, and if the offline harness must build it, its
list in `build-aux/offline-harness.sh` (it prints the features it does not build).

**Add a format.** A new module in layer 3, hooked in from `patchers/` and `auto.rs`; it goes into
`LAYERS`. Look at `docs/STATE-MACHINES.md` first: directory formats follow the phases
`validate → prepare → apply → verify`.

**Add a field to `PatchOptions`.** `utils/mt.rs`: field with docs, `Default`, `single_threaded()` and a
`with_*`; flag in the CLI's `parse_apply` (plus a line in `--help` and a test in `main.rs`); row in `docs/CONTRACTS.md`;
test in `tests/contracts.rs`. The struct is `#[non_exhaustive]`: adding fields breaks nobody.

**Add a CLI option or exit code.** `crates/ichigo-patcher-cli/src/main.rs`: help text,
`parse_apply`/`From<ichigo_patcher::Error>` and its test in the same file. Options accumulate and are combined
at the end: the order of the flags must not change the result.

## Test map

The vector tests compare against the reference implementation and **pass without checking anything** if `HDIFFPATCH_TV`
is missing (see `AGENTS.md`). "Corpus" = needs `HDIFFPATCH_TV`; "feature" = only compiles with it.

| File | What it tests | Needs |
|---|---|---|
| `contracts.rs` | Public contract: options, typed errors, detection, `DiffInfo`, `fsync` | nothing (some: feature `krdiff-create`) |
| `preflight.rs` | A missing codec is rejected before anything is created | build without codecs |
| `robustness.rs` | Hostile diffs: error, never a panic or half-written output; `.ichigo-tmp` does not survive | partly corpus |
| `krdiff.rs`, `krdiff_safety.rs` | KrDiff: round trip, real samples, cases that must not destroy the source | feature `krdiff-create` |
| `formats.rs` | One pass per format: HDIFF13, SF20, W26 | corpus |
| `compression.rs` | Each codec | corpus + `codec-*` |
| `checksums.rs` | Each digest and detection of corrupt diffs | corpus + `hash-*` |
| `dir_diff.rs` | Directories (HDIFF19) with h13, sf20 and w26 payloads | corpus |
| `edge_cases.rs` | Empty, one byte, identical, `extraData` | corpus |
| `threading.rs` | Identical output for any `threads` and budget | corpus |
| `window_geometry.rs` | W26 window arithmetic with `MetaRing` | corpus |

The thread-lifecycle and temp-file tests are unit tests: `src/utils/mt.rs` and `src/patchers/hdiff.rs`.
`common/mod.rs` is the support code (corpus loading).

## What not to touch without measuring or without new tests

See "What NOT to touch" in `docs/STATE-MACHINES.md` (atomic commit via `.ichigo-tmp`, W26 window arithmetic,
`CombinedStream`, `PipelineConfig` degradation). Performance changes: measure first with
real data; `PatchOptions::default` documents the existing measurements.

## Changing the public API

Read `docs/CONTRACTS.md` first: it says what is contract (signatures, format detection, disk effects,
errors, exit codes) and which compatibility decisions remain open. A change to the surface
(method, field or variant) fails `public-api-snapshot`: this is deliberate; review the diff of `docs/public-api.txt`
as an API change. A change in
observable behavior needs its test in `crates/ichigo-patcher/tests/contracts.rs` and the corresponding row
in that document. `PatchOptions` and `DiffInfo` are `#[non_exhaustive]`: adding fields is compatible (D11).

## Decisions already made

`docs/DECISIONS.md`. Before "improving" something that looks odd, check whether it is there.
