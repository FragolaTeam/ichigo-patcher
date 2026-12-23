# ichigo-patcher

[![CI](https://github.com/FragolaTeam/ichigo-patcher/actions/workflows/ci.yml/badge.svg)](https://github.com/FragolaTeam/ichigo-patcher/actions/workflows/ci.yml)

Part of [FragolaTeam](https://github.com/FragolaTeam); it is the patching engine of the Ichigo launcher.

```sh
git clone https://github.com/FragolaTeam/ichigo-patcher.git
```

A modular, hardened and fast Rust patcher for [HDiffPatch](https://github.com/sisong/HDiffPatch)
formats and Kuro's `KrDiff`. It is a rework of
[`hdiffpatch-rs`](https://github.com/TwintailTeam/hdiffpatch-rs) (MIT, © TukanDev) targeting **Rust 1.88**.

```
crates/
  ichigo-patcher/       library (the patching engine)
  ichigo-patcher-cli/   `ichigo-patcher` command line tool
```

## What changed compared to hdiffpatch-rs

| Area | Change |
|------|--------|
| **Modular** | Codecs, digests and KrDiff are Cargo features (`codec-zstd`, `codec-zlib`, `codec-bzip2`, `codec-lzma`, `hash-md5`, `hash-sha`, `hash-blake3`, `hash-xxh3`, `krdiff`, `krdiff-create`). Workspace split into library + CLI. New format-agnostic `Patcher` that auto-detects the diff type. |
| **Typed errors** | `ichigo_patcher::Error` (`Io`, `InvalidPatch`, `Unsupported`, `UnsafePath`, `SizeMismatch`, `ChecksumMismatch`, `LimitExceeded`) replaces `Box<dyn Error>`. `try_apply()` / `try_create()` return it; the old `bool` `apply()` / `create()` remain. Paths are `impl Into<PathBuf>` (existing `String` call sites still compile). |
| **Safety** | `#![forbid(unsafe_code)]`. Path traversal (`..`, absolute paths, prefixes) in directory diffs is rejected (`UnsafePath`). Header-driven allocations are bounded (1 GiB cap, capped preallocation, fallible). Decompressors can no longer inflate past their declared size. All `expect()` panics in the cover/RLE engine are now errors; covers are bounds-checked; RLE runs can no longer overrun the shared buffer; index tables are range-checked (off-by-one fixed). A diff naming a digest this build cannot compute is refused unless `PatchOptions::with_allow_unverified(true)`. Single-file output goes to `<dest>.ichigo-tmp` (created exclusively: a leftover one makes the next apply fail with `AlreadyExists` until deleted) and is renamed only on success (so `source == dest` is safe and failures leave nothing behind). The finished file is flushed to disk (`fsync`, then the directory) before the rename unless `PatchOptions::with_fsync(false)` / `--no-fsync`. |
| **Speed** | Adler32/Adler64 use deferred modular reduction instead of one `%` per byte. KrDiff cover wrap-around is O(1) instead of a loop. `PatchOptions::auto()` picks threads for you. Release profile uses fat LTO + 1 codegen unit. |

## Library

```rust
use ichigo_patcher::{Patcher, PatchOptions};

fn main() -> ichigo_patcher::Result<()> {
    let p = Patcher::open("old.bin", "update.hdiff", "new.bin")?   // format auto-detected
        .with_options(PatchOptions::auto());
    println!("{}", p.info()?);
    p.apply()
}
```

Direct access: `HDiff` (HDIFF13 / HDIFF19 / SF20 / W26) and `KrDiff` (apply, `try_create`).

```toml
# smaller build: only zstd + KrDiff apply
ichigo-patcher = { git = "https://github.com/FragolaTeam/ichigo-patcher", default-features = false, features = ["krdiff", "codec-zstd"] }
```

A diff that needs a codec you compiled out fails with `Error::Unsupported`.

## CLI

```sh
cargo run --release -p ichigo-patcher-cli -- apply -j auto old.bin update.hdiff new.bin
ichigo-patcher info update.hdiff
ichigo-patcher create ./old_dir ./new_dir update.krpdiff
```

## Formats

`HDIFF13`, `HDIFF19` (directory; payload 13/SF20/W26), `HDIFFSF20`, `HDIFFW26`, `KrDiff`.
Compression: zstd, zlib/pzlib, bz2/pbz2, lzma, lzma2. Checksums: crc32, adler32/64, fadler32/64/128,
md5, sha1/256/512, blake3, xxh3, xxh128. (lz4, brotli, lzham, tuz: not implemented.)
New-data digests are verified for `HDIFFW26`, directory diffs and KrDiff.

## Testing

```sh
build-aux/check.sh quick      # architecture rules, ~1 s, python3 only
build-aux/check.sh offline    # + tests on a stubbed copy (no crates.io); what it skips: build-aux/offline-harness.sh
build-aux/check.sh full       # what CI runs
cargo test --workspace --release                       # unit + round-trip + robustness tests
./crates/ichigo-patcher/tests/vectors/generate.sh /tmp/hdiffvec /path/to/hdiffz
HDIFFPATCH_TV=/tmp/hdiffvec cargo test --workspace --release   # + upstream-generated vectors
```
With the corpus, `tests/robustness.rs` also truncates and bit-flips ~1.5k real upstream diffs and
asserts the patcher never panics and never leaves partial output.

Public behaviour (format detection, disk effects, validation, errors, exit codes) is specified in
[docs/CONTRACTS.md](docs/CONTRACTS.md) and pinned by `crates/ichigo-patcher/tests/contracts.rs`.

Changing the code? Read [docs/CHANGING.md](docs/CHANGING.md) first (module layers, invariants and the
rule that guards each, recipes); past decisions are in [docs/DECISIONS.md](docs/DECISIONS.md).

## Known limits

* Symlinks already present inside the destination tree are not inspected.
* Directory patches write in place (only single-file output is atomic).
* Diff/source paths are handed to some internals as lossy UTF-8; non-UTF-8 file names are unsupported there.

## Links

* Repository: <https://github.com/FragolaTeam/ichigo-patcher>
* Issues: <https://github.com/FragolaTeam/ichigo-patcher/issues>
* Organization: <https://github.com/FragolaTeam>

## Credits & license

MIT. Based on `hdiffpatch-rs` by TukanDev, which builds on sisong's
[HDiffPatch](https://github.com/sisong/HDiffPatch) and CollapseLauncher's
[SharpHDiffPatch.Core](https://github.com/CollapseLauncher/SharpHDiffPatch.Core).
