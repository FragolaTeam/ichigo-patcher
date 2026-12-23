# Implicit state machines in ichigo-patcher

Audit of `crates/ichigo-patcher` and `crates/ichigo-patcher-cli` (≈5.3k lines). Guiding criterion:
UX (what the person using the launcher/CLI sees), DX (whoever maintains the code) and AX (agents that
read, test or call it), **without changing observable behavior except where indicated**.

Audit environment: no crates.io or 1.88 toolchain, so **the workspace could not be built nor `cargo test`
run**. The only thing touched (S5) is `std`-only code, compiled and tested in isolation with stable rustc 1.97
(`rustc --test`, 30 runs with no failures). Everything else remains as a proposal ordered by risk.

Action legend: **APPLIED** · **SAFE** (local change, covered by existing/easy tests) ·
**DECIDE** (changes behavior in an edge case; needs your approval) · **LEAVE** (the
state is correct and contained; refactoring would only add risk).

## Inventory

| # | Where | Real states | How it is encoded today | Action |
|---|-------|-------------|-------------------------|--------|
| S1 | `header.rs`, `hdiff.rs:35,81,117-124`, `dir.rs:66-67`, `auto.rs` | Payload type: `HDiff13` / `Sf20` / `W26` / directory(+payload) | 2 booleans + 1 `Option` (`is_single_compressed_diff`, `window_diff_info`, `is_input_dir && is_output_dir`) **reinterpreted in 3 places** | **APPLIED** (`PayloadKind`) |
| S2 | `Header::try_parse_header_info` | magic → version → (dir \| single \| non-single) → inner payload | `&mut HeaderInfo` filled in by side effects; `dir.rs` **parses it again** over `self.header_info` | SAFE (S1 only) / LEAVE the re-parse |
| S3 | `HDiff::try_apply` (single file) | Idle → Tmp created → Written → Verified → Renamed \| Cleaned up | `match` on `write_single`; correct and atomic | LEAVE (+ optional `Drop` guard) |
| S4 | `PatchDir::patch`, `KrPatchDir::patch` | Validate → Prepare outputs (**truncate**) → Stream → Verify → Done | Linear sequence without named phases; failure = partial output | **APPLIED** (F4/F5; named phases pending) |
| S5 | `mt.rs`: `ThreadedWriter`, `ThreadedReader`, `WindowPrefetcher` | Running → (Error \| EOF) → Closed; thread alive / dead | channels + `failed: bool` (**written, never read**), `eof: bool` | **APPLIED** (writer F1, reader F7 + F9) |
| S6 | `w26.rs::run_windows` | metadata ring (initial load + half-turn reloads) + old-window cache + prefetch queue | `MetaRing` (schedule + ring storage); `last_old_pos/end` and `prefetch` remain local | **APPLIED** (`MetaRing`, compared against the original logic) |
| S7 | `step_engine.rs`: `Rle0Decoder`, `Covers` | Rle0: ReadZeroLen → Zero(n) → ReadValueLen → Value(n) → … | `need_decode0: bool` + `len0` + `lenv` (4 states in 1 bool + 2 counters) | **APPLIED** (`Rle0State`, differential test) |
| S8 | `cover_engine.rs`: `RleRefClip`, flush | Pending run: None \| Set(value,n) \| Copy(n); "last cover" | `mem_set_length/mem_copy_length/mem_set_value` + magic numbers `rle_type == 3/2`; `next_cover_index == 0` as "is the last one" | **APPLIED** (constants + `is_last()`) |
| S9 | `krdir.rs::DigestSink` | InFile(i, remaining) → Between files → End (the rest passes through unhashed) | `idx`, `remaining`, `cur: Option`, `done` | **APPLIED** (F3) |
| S10 | `binary.rs::CombinedStream` | global cursor ↔ (file index, offset) | `position`, `index`, `start_positions` + `metadata()` on every iteration | LEAVE (measure before touching) |
| S11 | `ichigo-patcher-cli::parse_apply` | sequential argument parser | `opts` is **reassigned** | **APPLIED** (F2) |
| S12 | `PipelineConfig::from_budget` | multithreaded ⇄ single-threaded by budget | silent degradation to `threads=1` | LEAVE (+ optional log) |
| S13 | `CompressionMode`/`ChecksumMode` + `is_available()` | capability: available \| compiled out \| unknown | `Unsupported(String)` + `cfg!` | **APPLIED** (F6) |

## Findings (ordered by impact)

**F1 — Real error lost in `ThreadedWriter` (APPLIED).** If the writer thread fails (full disk,
permissions…), `push()` returned a generic `BrokenPipe: "writer thread stopped"` and the real error was
discarded when `join`ing in `Drop`. Reproduced: with `-j auto`, a full disk showed up as
"I/O error: writer thread stopped". Now `worker_failure()` `join`s the thread (already finished) and
returns the original error (`StorageFull` in the test). It only changes the *value* of the error on the failure path;
the happy path is identical. New tests in `mt.rs`: `threaded_writer_preserves_bytes` and
`threaded_writer_reports_the_real_io_error`. UX effect (correct message), DX (the `failed` field now
means something) and AX (error classifiable by `kind()`).

**F2 — `--threads auto` overrides earlier options (APPLIED).** `ichigo-patcher apply --allow-unverified
-j auto ...` and `--budget 8 -j auto` discard what came before because `opts = PatchOptions::auto()`
reassigns. Fix applied: accumulate `threads: Option<usize>`, `budget`, `allow_unverified` and build
`PatchOptions` once at the end (`auto()` only decides the value of `threads`). Flag order stops
mattering; any invocation that works today stays the same.

**F3 — Verification that is silently skipped (APPLIED).** `verify_new_files` returns `Ok(())` if
`got.len()` or `new_file_checksums.len()` do not match `new_files.len()`. By construction the
number of checksums always matches, so it only fires if the stream ended before closing the
last file — exactly the case that should fail. It contradicts the project's policy ("a check that cannot be run is an error"). Now both cases are errors (`InvalidData`, with the file name in the message of the failing digest). It only changes already-damaged diffs. If some real Kuro diff had a digest table of a different size than its file list (it does not happen in the ones generated by `create`), the place to relax is `verify_new_files`, first check.

**F4 — KrDiff with empty source (APPLIED).** `KrPatchDir::patch` creates and
pre-sizes (`set_len`) the new files and, if `old_files` or `new_files` is empty, does
`return Ok(())` **without applying or verifying anything** → files full of zeros. If the source is empty and there are new
files, we would expect `new_data` to fill them. Reproduced with a test (zero output). Now a source with no files uses an empty reader, the data comes from the diff and is verified; it is only skipped when there are no new files to write. To be able to produce that diff, `create` no longer opens streams it does not need (before, it failed with trees that had no files).

**F5 — Directory with `dest == source` (APPLIED).** `get_ref_new_streams` opens with `truncate(true)`
after opening the old ones: if both trees coincide, the source is destroyed before being read and the
failure arrives at the end (checksum). The README already says "write in place", but the destructive mode is not
rejected. A finer guard than comparing roots: `safety::ensure_no_clobber` rejects (`Error::Unsupported`, before truncating anything) only when an output file resolves to the same file as an input one. This way pure additions over an existing tree keep working. Applied to KrDiff (integration test) and to HDIFF19 directories (unit test of the guard; without the hdiffz corpus there is no end-to-end test).

**F6 — Unavailable codec is discovered late (APPLIED).** The checksum is validated before starting
(`is_available`), but a codec compiled out fails in `open_decompressor` with the `.ichigo-tmp`
already created (it is cleaned up, but late). Preflight `CompressionMode::is_available()` in `HDiff::try_apply` and KrDiff, **only if some section is actually compressed** (`HeaderInfo::uses_compression`): a diff that names a codec but stores everything uncompressed still applies, and a test pins that.

**F7 — Reader after error returns EOF (APPLIED).** `ThreadedReader` sets `eof = true` when propagating an
`Err`; a later read returns `Ok(0)`, indistinguishable from a clean end. Today all
consumers use `read_exact` and see the first error, so there is no active bug; the error is now sticky (the `ErrorKind` + message are repeated).

**F9 — Read after EOF underflowed (APPLIED, found by the F7 test).** `ThreadedReader` did not reset `pos` when dropping the buffer; a `read` after `Ok(0)` computed `0 - pos` and panicked (debug) or sliced out of range (release). Now `pos = 0` and EOF is repeatable.

**F8 — Duplicated predicate (APPLIED).** `is_dir && header.is_input_dir && header.is_output_dir`
appears in `hdiff.rs:35` and `:81`; the payload selection in `hdiff.rs:117-124` and `dir.rs:66-72`.
An `enum PayloadKind { Hdiff13, Sf20, W26 }` + `HeaderInfo::payload_kind()` and
`is_directory_patch()` make it explicit and make `window_diff_info = Some` with
`is_single_compressed_diff = true` unrepresentable. Mechanical change; the compiler flags all the uses.

## Status and next

**Done:** F1–F10, S1, S4, S5, S7, S8, S9, S11, S13, exit codes and `info --json`.

**F10 — `Error::ChecksumMismatch` was not constructed anywhere (APPLIED).** The three places that
compare digests (`w26.rs`, `dir.rs`, `krdir.rs`) returned a generic `InvalidData`, which ends up as
`InvalidPatch`; exit code 5 was unreachable. They now return the typed error
(verified end to end with a tampered diff: `checksum mismatch: [KrDiff] a.bin does not
match its stored digest (phase: verify)`).

**Named phases (S4, APPLIED).** Directory patches (KrDiff and HDIFF19) run in
`validate` → `prepare` → `apply` → `verify` and every error carries `(phase: ...)` at the end of the message,
keeping variant and `ErrorKind` (`Error::in_phase`, `error::in_phase`). Observable effect, only on failure
paths: validation ends *before* anything is created or truncated (in HDIFF19 the source size check
no longer leaves truncated outputs; in KrDiff the new directories are created after validating).

**`ichigo-patcher info --json` (AX, APPLIED).** One JSON object per line, fixed key order, `null` where not
applicable, escaped names. The text output without `--json` does not change.

**CLI exit codes:** 0 ok · 1 other · 2 usage · 3 I/O · 4 invalid patch or size ·
5 checksum · 6 unsupported (codec/digest/format absent, or overlapping source and destination) · 7 unsafe
path · 8 resource limit. Before, every failure exited with 1; wrong arguments go from 1 to 2.

**`MetaRing` (S6, APPLIED).** The window metadata schedule (full ring at the start, then
half a turn every `metaCount/2` windows) was spread across `loaded_meta_end`, `last_old_pos_for_meta`,
the array and two mask formulas inside `run_windows`. Now `MetaRing::due(wi)` returns the
`Refill { write_idx, len }` that is due (or nothing), `commit` records it and `get(wi)` reads the slot; reading the
batch stays in `read_meta_batch`. Verified with the 87,763 refills of all the combinations
`metaCount ∈ {2…64}` × `windowCount ∈ 0..=300` against a port of the original logic (identical), and with two
permanent tests: a table of reference schedules and a property (every window has its metadata
before it is used, no batch overwrites a pending slot or leaves the ring, exactly
`windowCount` are loaded). A mutation (constant `saved`) makes both fail. Not covered: W26 end to end
(requires the `HDIFFPATCH_TV` corpus).

## Automatic contracts

What this audit made clear (layers, typed errors, zero panics, exit codes) is now
watched by `build-aux/check-contracts.py` (16 rules with mutation tests), hooked into
`build-aux/check.sh` and CI. Also applied: the four remaining production `unwrap()`s
(`binary.rs` ×2, `mt.rs`, `create/krdir.rs`) became panic-free constructions, without changing the happy
path. The `types` ↔ `w26` cycle was eliminated by moving `WindowDiffInfo` to `types.rs` and its parser to
`utils/window_info.rs`. Usage guide in `docs/CHANGING.md`.

## What NOT to touch

S3 (atomic commit via `.ichigo-tmp` + rename: correct), S6 (the overlap arithmetic of
`compute_window_overlap`/`load_window_old` is validated against HDiffPatch; `MetaRing` is already extracted), S10 and S12 (without measurement there is
no evidence of benefit; `PatchOptions::default` itself documents the measurements).

## How it was verified (without crates.io)

Working copy with `crc32fast` replaced by a local stub, the optional dependencies removed and
`zstd` replaced in the KrDiff creator by "uncompressed" (cargo +stable, rustc 1.97, `--offline`).
**76 tests green**: lib 17, checksums 7, compression 6, dir_diff 4, edge_cases 5, formats 3,
krdiff 9, krdiff_safety 5, preflight 2, robustness 5, threading 4, window_geometry 4, CLI 5; plus
`--no-default-features` (lib + preflight), a binary smoke test (`info`, `info --json`, exit codes)
and a one-off check of the wrong digest path → `ChecksumMismatch` in the `verify` phase. No new
compiler warnings; the clippy output that remains is what was already there. Mutation checked: breaking a transition
of `Rle0State` makes the differential test fail.

**Not covered here:** real codecs (zstd/zlib/bz2/lzma), md5/sha/blake3/xxh3 hashes, the upstream
corpus (`HDIFFPATCH_TV`) and the HDIFF19 directory branch end to end (F5 and the phases
use the same code as KrDiff only at the compilation and unit-test level). Run
`cargo test --workspace --release` (and with `HDIFFPATCH_TV` if you have it) before merging.
