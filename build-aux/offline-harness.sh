#!/usr/bin/env bash
# Runs the test suite on a COPY of the workspace where everything that needs crates.io is stubbed.
# For sandboxes and agents without network access. The repository itself is never modified.
#
#   build-aux/offline-harness.sh                      cargo test --workspace --release
#   build-aux/offline-harness.sh test -p ichigo-patcher --lib
#   KEEP=1 build-aux/offline-harness.sh               keep the copy and print where it is
#
# What the copy changes: `crc32fast` becomes a small local crate (same CRC-32), every optional
# dependency is dropped, and the KrDiff creator stores data uncompressed instead of zstd.
# What that means: logic, error paths, state machines, threading and KrDiff/HDiff structure are
# exercised for real. NOT exercised: real codecs (zstd, zlib, bz2, lzma), the md5/sha/blake3/xxh3
# digests, `HDIFFPATCH_TV` upstream vectors. The many `unexpected cfg condition` warnings are expected
# (the features above are removed from the copy). Run `cargo test --workspace --release` on a machine
# with crates.io before merging anything that touches those.
set -euo pipefail

src="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d "${TMPDIR:-/tmp}/ichigo-offline.XXXXXX")"
cleanup() { [ "${KEEP:-0}" = 1 ] && echo "kept: $work" || rm -rf "$work"; }
trap cleanup EXIT

cp -r "$src"/. "$work"/
rm -rf "$work/target" "$work/Cargo.lock" "$work/rust-toolchain.toml" "$work/.git"
mkdir -p "$work/stubs/crc32fast/src"

cat > "$work/stubs/crc32fast/Cargo.toml" <<'EOF'
[package]
name = "crc32fast"
version = "1.5.0"
edition = "2021"
EOF
cat > "$work/stubs/crc32fast/src/lib.rs" <<'EOF'
#![allow(clippy::all)] // a stub: only the code under test is linted
pub struct Hasher { s: u32 }
impl Hasher {
    pub fn new() -> Self { Hasher { s: 0xFFFF_FFFF } }
    pub fn update(&mut self, d: &[u8]) {
        for &b in d {
            let mut c = (self.s ^ b as u32) & 0xFF;
            for _ in 0..8 { c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 }; }
            self.s = c ^ (self.s >> 8);
        }
    }
    pub fn finalize(self) -> u32 { !self.s }
}
EOF

python3 -I - "$work" <<'EOF'
import re, sys
w = sys.argv[1]

def edit(path, fn):
    text = open(path, encoding="utf-8").read()
    new = fn(text)
    if new == text:
        sys.exit(f"offline-harness: patch for {path} changed nothing; update build-aux/offline-harness.sh")
    open(path, "w", encoding="utf-8").write(new)

def lib_manifest(t):
    real = re.search(r"^\[features\]\s*\n(.*?)(?=^\[)", t, re.M | re.S).group(1)
    names = set(re.findall(r"^([\w-]+)\s*=", real, re.M))
    covered = {"default", "full", "krdiff", "krdiff-create"}
    print("offline-harness: features NOT built here: " + ", ".join(sorted(names - covered)), file=sys.stderr)
    # Every real feature stays declared (so `cfg(feature = ...)` is known to rustc and clippy), but
    # only the ones above are on by default and none of them pulls in a crate.
    decl = "".join(f"{n} = []\n" for n in sorted(names - covered))
    t = re.sub(r"^\[features\]\s*\n.*?(?=^\[)",
               '[features]\ndefault = ["full"]\nfull = ["krdiff", "krdiff-create"]\nkrdiff = []\nkrdiff-create = ["krdiff"]\n' + decl + "\n",
               t, flags=re.M | re.S)
    t = re.sub(r"^(blake3|bzip2|digest|flate2|liblzma|md-5|sha1|sha2|xxhash-rust|zstd) = .*\n", "", t, flags=re.M)
    return t.replace('crc32fast = "1.5.0"', 'crc32fast = { path = "../../stubs/crc32fast" }')

edit(w + "/crates/ichigo-patcher/Cargo.toml", lib_manifest)
edit(w + "/Cargo.toml", lambda t: t.replace("members = [", 'members = ["stubs/crc32fast", ', 1))
edit(w + "/crates/ichigo-patcher/src/utils/create/krdir.rs",
     lambda t: t.replace("zstd::stream::encode_all(data, 3)?", "data.to_vec()"))
EOF

cd "$work"
if cargo +stable --version >/dev/null 2>&1; then cargo=(cargo +stable); else cargo=(cargo); fi
[ "$#" -eq 0 ] && set -- test --workspace --release
"${cargo[@]}" "$1" --offline "${@:2}"
