//! Layer 1. Streaming digests (`Checksum`): CRC32, the Adler/Fadler family, and md5/sha/blake3/xxh3 behind
//! `hash-*` features. `is_available` says whether *this build* can compute a digest; callers must treat an
//! unavailable one as an error unless `PatchOptions::allow_unverified` (D3). Tables live in `fadler_tables.rs`.

use crate::utils::fadler_tables::{FADLER32_TABLE, FADLER64_TABLE, FADLER128_TABLE};
use crate::utils::types::ChecksumMode;

const ADLER32_BASE: u32 = 65521;
const ADLER64_BASE: u64 = 0xFFFFFFFB;

pub(crate) enum Checksum {
    Crc32(crc32fast::Hasher),
    Adler32 {
        a: u32,
        b: u32,
    },
    Adler64 {
        a: u64,
        b: u64,
    },
    Fadler32 {
        a: u32,
        b: u32,
    },
    Fadler64 {
        a: u64,
        b: u64,
    },
    Fadler128 {
        a: u64,
        b: u64,
    },
    #[cfg(feature = "hash-md5")]
    Md5(md5::Md5),
    #[cfg(feature = "hash-sha")]
    Sha1(sha1::Sha1),
    #[cfg(feature = "hash-sha")]
    Sha256(sha2::Sha256),
    #[cfg(feature = "hash-sha")]
    Sha512(sha2::Sha512),
    #[cfg(feature = "hash-blake3")]
    Blake3(Box<blake3::Hasher>),
    #[cfg(feature = "hash-xxh3")]
    Xxh3(Box<xxhash_rust::xxh3::Xxh3>),
    #[cfg(feature = "hash-xxh3")]
    Xxh128(Box<xxhash_rust::xxh3::Xxh3>),
}

impl ChecksumMode {
    pub(crate) fn checksum_byte_size(&self) -> Option<usize> {
        Some(match self {
            ChecksumMode::Nochecksum => 0,
            ChecksumMode::Crc32 | ChecksumMode::Adler32 | ChecksumMode::Fadler32 => 4,
            ChecksumMode::Adler64 | ChecksumMode::Fadler64 | ChecksumMode::Xxh3 => 8,
            ChecksumMode::Fadler128 | ChecksumMode::Md5 | ChecksumMode::Xxh128 => 16,
            ChecksumMode::Sha1 => 20,
            ChecksumMode::Sha256 | ChecksumMode::Blake3 => 32,
            ChecksumMode::Sha512 => 64,
            ChecksumMode::Unsupported(_) => return None,
        })
    }

    /// Whether this build can actually compute the digest. A diff that names a digest we
    /// cannot compute must be rejected, never silently left unverified.
    pub(crate) fn is_available(&self) -> bool {
        // Written as early returns, not one `match` of `cfg!` arms: with every hash feature off the arms
        // fold to `false` and clippy (`match_like_matches_macro`) rejects the match in that build.
        match self {
            ChecksumMode::Unsupported(_) => return false,
            ChecksumMode::Md5 => return cfg!(feature = "hash-md5"),
            ChecksumMode::Blake3 => return cfg!(feature = "hash-blake3"),
            _ => {}
        }
        if matches!(
            self,
            ChecksumMode::Sha1 | ChecksumMode::Sha256 | ChecksumMode::Sha512
        ) {
            return cfg!(feature = "hash-sha");
        }
        if matches!(self, ChecksumMode::Xxh3 | ChecksumMode::Xxh128) {
            return cfg!(feature = "hash-xxh3");
        }
        true
    }

    pub(crate) fn new_checksum(&self) -> Option<Checksum> {
        #[cfg(any(feature = "hash-md5", feature = "hash-sha"))]
        use digest::Digest;
        Some(match self {
            ChecksumMode::Nochecksum | ChecksumMode::Unsupported(_) => return None,
            ChecksumMode::Crc32 => Checksum::Crc32(crc32fast::Hasher::new()),
            ChecksumMode::Adler32 => Checksum::Adler32 { a: 1, b: 0 },
            ChecksumMode::Adler64 => Checksum::Adler64 { a: 1, b: 0 },
            ChecksumMode::Fadler32 => Checksum::Fadler32 { a: 1, b: 0 },
            ChecksumMode::Fadler64 => Checksum::Fadler64 { a: 1, b: 0 },
            ChecksumMode::Fadler128 => Checksum::Fadler128 { a: 1, b: 0 },
            #[cfg(feature = "hash-md5")]
            ChecksumMode::Md5 => Checksum::Md5(md5::Md5::new()),
            #[cfg(feature = "hash-sha")]
            ChecksumMode::Sha1 => Checksum::Sha1(sha1::Sha1::new()),
            #[cfg(feature = "hash-sha")]
            ChecksumMode::Sha256 => Checksum::Sha256(sha2::Sha256::new()),
            #[cfg(feature = "hash-sha")]
            ChecksumMode::Sha512 => Checksum::Sha512(sha2::Sha512::new()),
            #[cfg(feature = "hash-blake3")]
            ChecksumMode::Blake3 => Checksum::Blake3(Box::new(blake3::Hasher::new())),
            #[cfg(feature = "hash-xxh3")]
            ChecksumMode::Xxh3 => Checksum::Xxh3(Box::new(xxhash_rust::xxh3::Xxh3::new())),
            #[cfg(feature = "hash-xxh3")]
            ChecksumMode::Xxh128 => Checksum::Xxh128(Box::new(xxhash_rust::xxh3::Xxh3::new())),
            #[allow(unreachable_patterns)]
            _ => return None, // compiled out: callers must check `is_available()`
        })
    }
}

impl Checksum {
    pub(crate) fn append(&mut self, data: &[u8]) {
        #[cfg(any(feature = "hash-md5", feature = "hash-sha"))]
        use digest::Digest;
        match self {
            Checksum::Crc32(h) => h.update(data),
            // Deferred modular reduction: reduce once per chunk instead of once per byte.
            // 5552 is zlib's NMAX (largest n keeping 255*n*(n+1)/2 + (n+1)*(BASE-1) < 2^32).
            Checksum::Adler32 { a, b } => {
                for chunk in data.chunks(5552) {
                    for &v in chunk {
                        *a += v as u32;
                        *b += *a;
                    }
                    *a %= ADLER32_BASE;
                    *b %= ADLER32_BASE;
                }
            }
            // a,b < 2^32 on entry; with 2^16-byte chunks b stays far below 2^64.
            Checksum::Adler64 { a, b } => {
                for chunk in data.chunks(1 << 16) {
                    for &v in chunk {
                        *a += v as u64;
                        *b += *a;
                    }
                    *a %= ADLER64_BASE;
                    *b %= ADLER64_BASE;
                }
            }
            // "fast adler": the byte is mapped through a scramble table and
            // accumulated without modular reduction (`_fast_adler_append`).
            Checksum::Fadler32 { a, b } => {
                for &v in data {
                    *a = a.wrapping_add(FADLER32_TABLE[v as usize] as u32);
                    *b = b.wrapping_add(*a);
                }
            }
            Checksum::Fadler64 { a, b } => {
                for &v in data {
                    *a = a.wrapping_add(FADLER64_TABLE[v as usize] as u64);
                    *b = b.wrapping_add(*a);
                }
            }
            Checksum::Fadler128 { a, b } => {
                for &v in data {
                    *a = a.wrapping_add(FADLER128_TABLE[v as usize]);
                    *b = b.wrapping_add(*a);
                }
            }
            #[cfg(feature = "hash-md5")]
            Checksum::Md5(h) => h.update(data),
            #[cfg(feature = "hash-sha")]
            Checksum::Sha1(h) => h.update(data),
            #[cfg(feature = "hash-sha")]
            Checksum::Sha256(h) => h.update(data),
            #[cfg(feature = "hash-sha")]
            Checksum::Sha512(h) => h.update(data),
            #[cfg(feature = "hash-blake3")]
            Checksum::Blake3(h) => {
                h.update(data);
            }
            #[cfg(feature = "hash-xxh3")]
            Checksum::Xxh3(h) | Checksum::Xxh128(h) => h.update(data),
        }
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        #[cfg(any(feature = "hash-md5", feature = "hash-sha"))]
        use digest::Digest;
        match self {
            Checksum::Crc32(h) => h.finalize().to_le_bytes().to_vec(),
            // `adler | (sum << half_bit)`; the modular variants already fit.
            Checksum::Adler32 { a, b } => (a | (b << 16)).to_le_bytes().to_vec(),
            Checksum::Adler64 { a, b } => (a | (b << 32)).to_le_bytes().to_vec(),
            Checksum::Fadler32 { a, b } => ((a & 0xFFFF) | (b << 16)).to_le_bytes().to_vec(),
            Checksum::Fadler64 { a, b } => ((a as u32 as u64) | (b << 32)).to_le_bytes().to_vec(),
            // adler128_t is written as two little-endian u64s: adler then sum.
            Checksum::Fadler128 { a, b } => {
                let mut out = a.to_le_bytes().to_vec();
                out.extend_from_slice(&b.to_le_bytes());
                out
            }
            #[cfg(feature = "hash-md5")]
            Checksum::Md5(h) => h.finalize().to_vec(),
            #[cfg(feature = "hash-sha")]
            Checksum::Sha1(h) => h.finalize().to_vec(),
            #[cfg(feature = "hash-sha")]
            Checksum::Sha256(h) => h.finalize().to_vec(),
            #[cfg(feature = "hash-sha")]
            Checksum::Sha512(h) => h.finalize().to_vec(),
            #[cfg(feature = "hash-blake3")]
            Checksum::Blake3(h) => h.finalize().as_bytes().to_vec(),
            #[cfg(feature = "hash-xxh3")]
            Checksum::Xxh3(h) => h.digest().to_le_bytes().to_vec(),
            #[cfg(feature = "hash-xxh3")]
            Checksum::Xxh128(h) => h.digest128().to_le_bytes().to_vec(),
        }
    }
}
