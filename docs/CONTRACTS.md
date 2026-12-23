# ichigo-patcher contracts

What the caller (the Ichigo launcher, the CLI, an agent) can assume, and where it is enforced. Claims about
behavior have a test in `crates/ichigo-patcher/tests/contracts.rs` (or in the test that is cited). The
`public-api-documented` rule requires every name exported in `lib.rs` to appear here.

## 1. Public surface

| Name | Purpose | Stability |
|---|---|---|
| `Patcher` | Entry point that detects the format: `detect`, `open`, `with_options`, `info`, `apply`, `diff_path` | Stable |
| `HDiff` | HDIFF13 / HDIFF19 / SF20 / W26: `new`, `with_options`, `info`, `try_apply` (+ `apply` → `bool`) | Stable |
| `KrDiff` | KrDiff (feature `krdiff`): `new`, `with_options`, `info`, `try_apply`, `try_create` (feature `krdiff-create`) (+ `apply`/`create` → `bool`) | Stable |
| `PatchOptions` | Threads, memory budget, `allow_unverified`, `fsync` | `#[non_exhaustive]`: built with `default()`/`auto()`/`single_threaded()` and `with_*`; public fields can be read and assigned |
| `DiffInfo`, `DiffFormat` | What a diff contains, without applying it | `DiffInfo` is `#[non_exhaustive]` (obtained from `info()`; `DiffInfo::new(format)` for tests); `DiffFormat` is exhaustive |
| `Error`, `Result` | Typed error (`#[non_exhaustive]`) | Variants may be added |
| Full surface (methods, fields, variants) | Pinned in `docs/public-api.txt`; the `public-api-snapshot` rule fails if it changes without `--bless-api` | Review as an API change |
| `error`, `patchers` | Public modules: `ichigo_patcher::error::{Error, Result}` and `ichigo_patcher::patchers::{HDiff, KrDiff, DiffInfo, DiffFormat, PatchOptions}` (same types as at the root) | Stable |
| `prelude` | Re-exports the above | — |

Everything else (`utils`, `safety`, `auto` internals) is private: it is not contract and may change.

## 2. Format detection

`Patcher::detect(diff)` reads only `diff`:

1. If the extension is `.krdiff` or `.krpdiff` (case-insensitive) and the file **reads as KrDiff**
   → `DiffFormat::KrDiff`. Without the `krdiff` feature it returns `KrDiff` and `Patcher::open` answers
   `Error::Unsupported`.
2. Otherwise, the header decides: `HDiff13`, `HDiffSf20`, `HDiffW26` (or `HDiff13` with `is_directory` for
   HDIFF19; the format described is that of the payload).
3. If that fails, the error is the one from the HDiff read (`Io` if it does not exist; `InvalidPatch` if it is not a diff).

**Documented limitation:** KrDiff and a standard HDIFF19 share the same header, so the
extension is the only signal. A KrDiff renamed to `.bin` is detected as HDiff and will fail when applied.
Use `KrDiff` directly if you do not control the file name.

## 3. Disk effects (what is created and when)

| Operation | Effect | If it fails |
|---|---|---|
| `info`, `detect` | Only reads the diff | Nothing to clean up |
| `try_apply` on a file | Creates `<dest>.ichigo-tmp` **exclusively**, flushes it to disk and renames it to `dest` | The own `.ichigo-tmp` is deleted; `dest` is left intact. `source == dest` is safe. If the `.ichigo-tmp` already exists: `Error::Io` with `ErrorKind::AlreadyExists` and it is not touched |
| `try_apply` on a directory (HDIFF19, KrDiff) | Writes in place, in phases `validate → prepare → apply → verify` | Validation fails **before** anything is created or truncated; from `prepare` on, the output may be left partial |
| `KrDiff::try_create` | Writes the diff | — |

An output file that resolves to the same file as one of the inputs is rejected before it is truncated
(`Error::Unsupported`, `safety::ensure_no_clobber`).

## 4. Input validation (a diff is hostile)

| Rule | Where | Error |
|---|---|---|
| Paths in the diff do not escape the directory (`..`, absolute, prefixes, NUL) | `safety::safe_join` | `UnsafePath` |
| A buffer requested by the header does not exceed 1 GiB; capacity hints are capped at 64 Ki without error | `safety` | `LimitExceeded` |
| Header sizes and cover counts are not negative | `HeaderInfo::validate`, called by `Header::try_parse_header_info` | `InvalidPatch` |
| A varint of more than 64 bits is an error (it used to be read as 0) | `binary::read_long_7bit*` | `InvalidPatch` |
| The diff's digest must be computable in this build, unless `allow_unverified` | `HDiff::try_apply` | `Unsupported` |
| The codec must be compiled in if any section is actually compressed | `HDiff::try_apply`, KrDiff | `Unsupported` |
| The source size matches the declared one | `HDiff::try_apply` | `SizeMismatch` |
| The output digest matches the stored one (W26, directories, KrDiff) | patch engines | `ChecksumMismatch` |

Full 64-bit values (KrDiff digests) travel through the varint reader as wrapping `i64` and are converted with
`as u64`; do not "fix" them to be non-negative.

## 5. Errors

`Error` classifies the failure; the message explains it. Directory patches append `(phase: <phase>)`.

| Variant | Means | `ichigo-patcher` exit code |
|---|---|---|
| `Io` | System failure (missing file, permissions, full disk); keeps the `ErrorKind` | 3 |
| `InvalidPatch` | Malformed, truncated or inconsistent diff | 4 |
| `SizeMismatch` | A declared size does not match the actual data | 4 |
| `ChecksumMismatch` | A stored digest does not match | 5 |
| `Unsupported` | Codec, digest or format absent from this build; overlapping source and destination | 6 |
| `UnsafePath` | Dangerous path in the diff | 7 |
| `LimitExceeded` | The diff asks for more memory than allowed | 8 |
| (CLI misuse) | Wrong arguments | 2 |
| (other) | Any future variant | 1 |

`io::Error` ↔ `Error`: `InvalidData` and `UnexpectedEof` become `InvalidPatch`, `Unsupported` becomes
`Unsupported`, the rest become `Io`. A typed `Error` that travels inside an `io::Error` is recovered intact.

### Threads, lifecycle and concurrency

All parallelism lives in `utils/mt.rs` (`std` threads + bounded channels; there is no global state,
timers, network, caches or environment variables). With `PatchOptions::threads == 1` (the default) no
thread is created.

| Resource | Owner | Stops when | Thread failure |
|---|---|---|---|
| `ThreadedReader` (reads and decompresses the diff) | `PatchW` | `Drop`: closes the buffer channel, drains and `join`s | I/O error repeated on every read; dead thread → `UnexpectedEof`, never a clean EOF |
| `ThreadedWriter` (writes the output) | `HDiff::write_single` | `finish()` (flush + `join`) or `Drop` (discards what is pending) | The thread's real error is recovered (full disk…) |
| `WindowPrefetcher` (reads source windows) | `PatchW` | `Drop`, even if requested windows remain uncollected | `next()` returns the I/O error |
| `<dest>.ichigo-tmp` | `TempOutput` | Renamed to `dest` on success; deleted in every other case (error, failed `rename`, panic) | — |

Rules: no thread outlives the call that created it (`Drop` always `join`s); the shutdown order is
reader/prefetch → writer → temp file deletion; no error path leaves a thread
waiting for a buffer that nobody will return (tests `window_prefetcher_drop_with_pending_requests_does_not_hang`
and `threaded_reader_producer_panic_is_an_error_not_eof`). The prefetch reopens the source by path and is only
used if that file has the validated size; otherwise it reads through the already validated handle.

Known limits (documented, not changed):

* **A single writer per `dest`, guaranteed.** The temp file is created with `create_new`: a second `try_apply`
  on the same destination fails with `AlreadyExists` without touching the first one's temp file (which is only deleted if the
  guard created it). Cost: a `.ichigo-tmp` left behind by a dead process blocks the next apply until it is
  deleted; the error message says so.
* **External interruption** (`kill`, power loss) may leave a `.ichigo-tmp`: it is safe to delete, but it must be
  deleted: the next run rejects it (`AlreadyExists`). There is no signal handler (the crate depends on none).
* **Durability (`PatchOptions::fsync`, on by default).** The temp file is flushed to disk
  (`sync_all`) before the `rename`, and then the directory is flushed (Unix only, and its failure does not count as a
  patch error): after a power loss you get either the previous `dest` or the new one in full, never an empty one. A
  failure of the first flush is an I/O error and deletes the temp file. It costs one flush per patch
  (`--no-fsync` in the CLI, `with_fsync(false)` in the library). Does not apply to directory patches (in place).
* Directory patches write in place (D4): an interruption leaves a partial output.

## 6. Open compatibility decisions

These things are contract today and have not been changed so as not to break anyone; changing them is a decision:

* `DiffInfo.compression` and `.checksum` are strings. In `HDiff` they come out normalized to lowercase; in `KrDiff`
  they come out exactly as they are in the file.
* `HDiff::apply(&mut self)` and `KrDiff::apply/create(&mut self)` return `bool` and print to stderr:
  they are kept for compatibility; the `try_*` methods are the recommended API.

## 7. `ichigo-patcher` CLI

* `ichigo-patcher info --json`: one object per line, keys in this order: `format`, `is_directory`, `compression`,
  `checksum`, `old_size`, `new_size`, `cover_count`, `window_count`, `old_file_count`, `new_file_count`
  (`null` where not applicable). Pinned by the CLI's `info_json_*` test.
* The order of the options does not change the result.
* Exit codes: table in §5; `ichigo-patcher --help` lists them and the `exit-codes` rule checks them.
