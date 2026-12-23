# Design decisions

A short record of decisions that cannot be deduced from the code. Format: what was decided, why, and what
would have to change to revert it. Add a new entry instead of rewriting an old one.

## D1 — Library errors are a typed enum

`ichigo_patcher::Error` (`#[non_exhaustive]`) replaces `Box<dyn Error>`. The caller (the launcher,
the CLI, an agent) decides with `match` or with the exit code, not by reading text. The `bool` APIs
(`apply`, `create`) are kept for compatibility and are the only ones that write to stderr.
Guarded by: `no-dyn-error`, `no-print`, `error-variants`.

## D2 — A diff is not trustworthy: errors, not panics

The library is used to patch games installed by users; a panic midway leaves the
launcher with no explanation. The four production `unwrap()`s that remained were replaced by
constructions that do not need the check (running sums in `CombinedStream`) or by an error
(`mt.rs`, `create/krdir.rs`); `no-panic` prevents any from coming back, and also `expect`, `panic!` and `assert!`.
Guarded by: `no-panic`.

## D3 — A check that cannot be run is an error

Strict digest verification (`verify_new_files`), codec preflight and rejection of unknown digests unless
`with_allow_unverified(true)`. Never "silently skipped".

## D4 — Directory patches have named phases

`validate → prepare → apply → verify`, with `(phase: …)` in the message. Validation ends before
anything is created or truncated. Directory patches write in place (they are not atomic); the single file
is (`.ichigo-tmp` + rename). If per-directory atomicity were wanted, you would have to write to a temporary
tree and rename it, with the disk cost that implies.

## D5 — Explicit, verifiable layers

The layer table is in `build-aux/check-contracts.py`, not in a diagram that rots. There were two
upward edges (`header`, `types` → `w26`) and a `types` ↔ `w26` cycle; they were removed by moving the
W26 header data to `types.rs` and its parser to `utils/window_info.rs` (code movement, same
behavior). `UPWARD_EDGES` is left empty and the `layers` rule prevents it from growing without justification.

## D8 — Explicit contracts and visible failures

Audit of implicit contracts (`docs/CONTRACTS.md`). Three changes, all only on failure paths or in
a case that did not work before:
* `Patcher::detect` treats `.krdiff`/`.krpdiff` as KrDiff if the file reads as such. Before, a real KrDiff
  was classified as a directory HDIFF13 and `apply` failed with "failed to fill whole buffer"
  (KrDiff and HDIFF19 share a header, so the extension is the only signal). Without that extension nothing changes.
* A varint of more than 64 bits is `InvalidPatch`; before it was decoded as `0`. KrDiff's 64-bit digests
  are still read the same way (test `full_64_bit_values_round_trip_through_the_i64_reader`).
* `HeaderInfo::validate` rejects negative sizes and cover counts when parsing the header, instead of
  `info()` showing them as 0.

## D9 — Formatting and clippy are part of `check.sh full`

The tree is formatted with `cargo fmt` (default configuration) and `cargo clippy --all-targets
--all-features -- -D warnings` passes with the pinned compiler (1.88). `full` and CI check both. The size limits
of `file-size` are measured on formatted code and only count production lines (the `#[cfg(test)]` module
does not count), so neither formatting nor adding tests triggers the rule. The new `#[allow(clippy::too_many_arguments)]`
(3) are counted in `ALLOWED_LINTS`; refactoring those signatures into a parameter struct would be the
next step, with no urgency.

## D10 — Side effects: explicit owner and shutdown

Audit of threads and I/O (`docs/CONTRACTS.md`, "Threads, lifecycle and concurrency"). Four fixes,
all on failure paths; the happy path does not change:
* `WindowPrefetcher::drop` blocked if, on an error exit, more windows had been requested than there were buffers;
  it now closes the buffer channel before draining.
* `ThreadedReader` took the death of the producer thread for a clean EOF; it is now `UnexpectedEof`.
* The `.ichigo-tmp` becomes the property of `TempOutput` (it is also deleted if the `rename` fails or on panic).
* The prefetch is only used if the reopened source has the validated size.
What was deliberately not touched: exclusive temp file and `fsync` (they change observable behavior; see the open
decisions in CONTRACTS).

## D11 — `non_exhaustive` on the options, and `fsync` by default

`PatchOptions` and `DiffInfo` are `#[non_exhaustive]`: this is incompatible exactly once (whoever builds them with
literals must switch to `default()`/`with_*` or to `DiffInfo::new`) and in exchange new fields no longer break anyone.
The first to take advantage of the change: `PatchOptions::fsync` (true by default). Durability order of a
single-file patch: write temp → `sync_all` → `rename` → flush directory. `sync_all` was chosen (not
`sync_data`) because the file size is metadata that must survive, and flushing the directory is best-effort
because not every filesystem supports it. To revert: `fsync: false` by default.

## D12 — Exclusive temp file: a foreign `.ichigo-tmp` is neither overwritten nor deleted

Before, `File::create` truncated an existing `.ichigo-tmp`: two patches to the same destination corrupted the output and the
loser deleted the other's temp file. Now `TempOutput::create` uses `create_new`, returns `AlreadyExists` with a
message that explains the two causes (another patch in progress, or an interrupted run) and only arms the automatic
deletion *after* creating the file. Accepted trade-off: after a `kill -9` the temp file has to be deleted by
hand (before, it was silently overwritten). To revert: `File::create` and accept the risk of two writers.

## D13 — The agent environment is part of the contract

`AGENTS.md` (≤ 90 lines, loaded by every session) routes; `docs/` details; each file's `//!` states the layer, what it owns
and what not to touch. Three rules make it enforceable (`module-docs`, `agent-entry`, `tests-mapped`) and `docs-links` checks
the cited paths, so the documentation does not rot silently. The vector tests are vacuous without the
corpus: `check.sh` warns about it because `cargo test` hides the `SKIPPED` messages. What was not done: duplicating docs that
would only repeat the function name, or generating the documentation (it goes stale just the same and does not explain the why).

## D14 — Fitness functions: what is checked and why these

Criterion: each rule guards something that already broke or that a decision promises, it is decided by reading text (0.2 s, no
network, deterministic order) and each has a mutation in `--self-test`. Added in this phase: `thread-ownership`
(D10), `no-ambient-state` (reproducible patches), `fs-effects` (D3/D4: nothing is created outside the apply
modules), `critical-tests` (deleting or renaming a past-bug test fails) and `public-api-snapshot` (the public
surface is a versioned file, without `cargo-public-api`). Rejected because of false positives or cost: a cyclomatic
complexity limit, percentage coverage, forbidding `as` (there are legitimate byte conversions) and an external
dependency linter. Every new rule requires extending `SELF_TESTS`; the lists (`FS_EFFECT_MODULES`,
`CRITICAL_TESTS`) are small on purpose: growing them for no reason turns them into noise.

## D6 — A single validation entry point

`build-aux/check.sh` is what CI runs and what anyone (person or agent) should run.
`offline` exists because working environments without network are common; its limits are printed
in the header of `build-aux/offline-harness.sh` and in `docs/CHANGING.md`.

## D7 — What was left as it was, on purpose

`S3`, `S6`, `S10`, `S12` of `docs/STATE-MACHINES.md`: correct and contained; refactoring them added
risk with no evidence of benefit (S6 was touched only in the metadata schedule: `MetaRing`, with
an exhaustive comparison against the original logic and permanent geometry tests).
