# ichigo-patcher: agent guide

Rust workspace: `crates/ichigo-patcher` (library: applies HDiffPatch `HDIFF13`/`SF20`/`W26` and KrDiff diffs to
installed game files) and `crates/ichigo-patcher-cli` (binary `ichigo-patcher`). Diffs are untrusted input. The library is
embedded in the Ichigo launcher, so a panic or a half-written file is the worst outcome.

## Validate (cheapest that covers your change)

| Command | Time | Proves |
|---|---|---|
| `python3 build-aux/check-contracts.py` | 1 s | architecture rules (see below); `--only <id>`, `--list`, `--graph` |
| `build-aux/check.sh offline` | ~1 min | + clippy and every test on a stubbed copy, **no network** |
| `build-aux/check.sh full` | CI | + rule self-test, fmt, clippy `--all-features`, real tests, feature matrix |
| `build-aux/offline-harness.sh test -p ichigo-patcher --lib -- <name>` | s | one test, same stubs |

Run `offline` **before** editing so you know what green looks like. Sandbox without network: use `cargo +stable`
(the pinned 1.88 toolchain needs a download); never `cargo` with the pinned toolchain offline.

**Green is not proof of everything.** The offline harness stubs codecs and md5/sha/blake3/xxh3, and every vector
test (formats, codecs, digests, windows, threading) passes *vacuously* unless `HDIFFPATCH_TV=<corpus dir>` is set
(see `crates/ichigo-patcher/tests/vectors/generate.sh`). `check.sh` prints a NOTE when it is unset. If you touch
`utils/patch/*`, `checksum.rs` or `compression.rs`, say plainly that the corpus was not run.

## Rules that are enforced (a violation prints `rule-id  path:line  message`)

- No `unsafe`, no `unwrap/expect/panic!/assert!`/unchecked indexing outside `#[cfg(test)]`: return `Error` (`no-panic`).
- Module layers only point down; no cycles (`layers`, `no-cycles`; table at the top of `check-contracts.py`).
- Library returns `Error`, never `Box<dyn Error>`; it never prints (`no-dyn-error`, `no-print`).
- `#[allow(...)]` is counted debt (`allow-ratchet`); every `//!` doc present (`module-docs`); files <= 800 production lines.
- Everything exported in `lib.rs` is described in `docs/CONTRACTS.md`; every `Error` variant is built somewhere, has an
  exit code and a README line (`public-api-documented`, `error-variants`, `exit-codes`).
- Threads/locks only in `utils/mt.rs`; no env/clock/globals in the library; only apply/create modules touch the disk
  (`thread-ownership`, `no-ambient-state`, `fs-effects`). Guard tests can't vanish (`critical-tests`).
- Public methods/fields/variants are pinned in `docs/public-api.txt`; an intentional API change is
  `python3 build-aux/check-contracts.py --bless-api` plus a `docs/CONTRACTS.md` row (`public-api-snapshot`).
- Every cargo feature used is declared and documented (`features`); toolchain is identical everywhere (`toolchain-sync`).
- CI only calls `build-aux/check.sh full`; do not add cargo steps to `.github/workflows/ci.yml` (`ci-entrypoint`).

## Where to change things

| Task | Start at | Recipe |
|---|---|---|
| New codec / digest / feature / format / `Error` variant | `docs/CHANGING.md` "Recipes" | exact file list per case |
| New `PatchOptions` field | `utils/mt.rs` (struct, `default`, `single_threaded`, `with_*`), CLI `parse_apply`, row in `docs/CONTRACTS.md`, test in `tests/contracts.rs` | struct is `#[non_exhaustive]` |
| CLI flag or exit code | `crates/ichigo-patcher-cli/src/main.rs` (help text, `parse_apply`, `From<Error>`) | tests are in the same file |
| Public behaviour (detection, disk effects, errors) | `docs/CONTRACTS.md` + `tests/contracts.rs` | behaviour change needs both |
| Anything threaded or touching `.ichigo-tmp` | `utils/mt.rs`, `patchers/hdiff.rs` | lifecycle table in CONTRACTS "Threads…" |

## Looks wrong, is deliberate (do not "fix"; reasons in `docs/DECISIONS.md`)

- 64-bit digests are varints read through `i64` wraparound (`binary.rs`); a varint over 64 bits is an error.
- `Patcher::detect` treats `.krdiff`/`.krpdiff` as KrDiff because KrDiff and HDIFF19 share a header (D8).
- Single-file output: exclusive `<dest>.ichigo-tmp` -> `fsync` -> rename -> directory `fsync`. A stale temp file
  makes the next apply fail with `AlreadyExists` on purpose (D10-D12). Directory patches write in place (D4).
- `PatchOptions::default()` is single-threaded: threads were measured and do not always pay (see its doc).
- `HDiff::apply`/`KrDiff::apply/create` return `bool` and print: legacy API, kept for compatibility.
- `MetaRing`, window arithmetic, `CombinedStream`, `Rle0State`: pinned by tests; read `docs/STATE-MACHINES.md` first.

## Conventions

- Internal functions return `std::io::Result`; `Error::from(io::Error)` restores the typed variant
  (`InvalidData` -> `InvalidPatch`, `Unsupported` -> `Unsupported`). Directory patches tag `Error::in_phase(..)`.
- A refusal must happen before anything is created or truncated (codec/digest availability, size checks).
- Comments say *why*; do not restate code. New decision -> append `Dn` to `docs/DECISIONS.md` (never rewrite one).
- Bug fix: write the failing test first. Concurrency tests must use a timeout (`must_finish` in `mt.rs`) so a
  regression hangs nothing.
- New dependency or feature: needs a `Dn` entry and the README row; keep the offline harness list in sync.
- Docs, code and comments are English. Paths in backticks are checked (`docs-links`), so renames fail loudly.

## Read next (only what the task needs)

`docs/CHANGING.md` workflow, recipes, test map · `docs/CONTRACTS.md` public contract and open compatibility decisions ·
`docs/STATE-MACHINES.md` what not to touch · `docs/DECISIONS.md` why things are the way they are.
