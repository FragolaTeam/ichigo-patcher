//! Layer 2. Shared decoder for step-based formats (SF20 and W26 windows): packed varints, cover lists,
//! the RLE0 state machine (`Rle0State`) and the `OldSource` abstraction over a stream or an in-memory window.
//! Everything read here comes from a hostile diff: errors, never panics, never unchecked indexing.

use crate::utils::types::SeekableRead;
use std::io::{Error, ErrorKind, Read, SeekFrom, Write};

#[inline(always)]
fn bad(msg: &'static str) -> Error {
    Error::new(ErrorKind::InvalidData, msg)
}

pub(crate) trait OldSource {
    fn size(&self) -> u64;
    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> std::io::Result<()>;
}

pub(crate) struct StreamOld<'a> {
    inner: &'a mut dyn SeekableRead,
    pos: u64,
    size: u64,
}

impl<'a> StreamOld<'a> {
    pub fn new(inner: &'a mut dyn SeekableRead, size: u64) -> std::io::Result<Self> {
        let pos = inner.seek(SeekFrom::Start(0))?;
        Ok(Self { inner, pos, size })
    }
}

impl<'a> OldSource for StreamOld<'a> {
    #[inline]
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> std::io::Result<()> {
        if pos != self.pos {
            self.inner.seek(SeekFrom::Start(pos))?;
            self.pos = pos;
        }
        self.inner.read_exact(buf)?;
        self.pos += buf.len() as u64;
        Ok(())
    }
}

pub(crate) struct MemOld<'a> {
    pub data: &'a [u8],
}

impl<'a> OldSource for MemOld<'a> {
    #[inline]
    fn size(&self) -> u64 {
        self.data.len() as u64
    }

    #[inline]
    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> std::io::Result<()> {
        let start = pos as usize;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| bad("old read overflow"))?;
        if end > self.data.len() {
            return Err(bad("old read out of window bounds"));
        }
        buf.copy_from_slice(&self.data[start..end]);
        Ok(())
    }
}

#[inline]
pub(crate) fn unpack_uint_with_tag(p: &mut &[u8], tag_bit: u32) -> std::io::Result<u64> {
    let s = *p;
    if s.is_empty() {
        return Err(bad("packed uint: unexpected end of data"));
    }
    let code = s[0];
    let mask = (1u8 << (7 - tag_bit)).wrapping_sub(1);
    let mut value = (code & mask) as u64;
    let mut i = 1usize;
    if (code & (1u8 << (7 - tag_bit))) != 0 {
        loop {
            if (value >> (64 - 7)) != 0 {
                return Err(bad("packed uint: value overflow"));
            }
            if i >= s.len() {
                return Err(bad("packed uint: unexpected end of data"));
            }
            let code = s[i];
            i += 1;
            value = (value << 7) | (code & 0x7F) as u64;
            if (code & 0x80) == 0 {
                break;
            }
        }
    }
    *p = &s[i..];
    Ok(value)
}

#[inline]
pub(crate) fn unpack_uint(p: &mut &[u8]) -> std::io::Result<u64> {
    unpack_uint_with_tag(p, 0)
}

pub(crate) fn read_packed_uint(r: &mut dyn Read) -> std::io::Result<u64> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    let mut value = (b[0] & 0x7F) as u64;
    if (b[0] & 0x80) != 0 {
        loop {
            if (value >> (64 - 7)) != 0 {
                return Err(bad("packed uint: value overflow"));
            }
            r.read_exact(&mut b)?;
            value = (value << 7) | (b[0] & 0x7F) as u64;
            if (b[0] & 0x80) == 0 {
                break;
            }
        }
    }
    Ok(value)
}

#[inline]
pub(crate) fn read_sign_pos_by_last_pos(p: &mut &[u8], last_pos: &mut u64) -> std::io::Result<()> {
    if p.is_empty() {
        return Err(bad("signed pos: unexpected end of data"));
    }
    let is_neg = (p[0] >> 7) != 0;
    let abs_delta = unpack_uint_with_tag(p, 1)?;
    if is_neg {
        *last_pos = last_pos
            .checked_sub(abs_delta)
            .ok_or_else(|| bad("signed pos underflow"))?;
    } else {
        *last_pos = last_pos
            .checked_add(abs_delta)
            .ok_or_else(|| bad("signed pos overflow"))?;
    }
    Ok(())
}

struct Covers<'a> {
    cache: &'a [u8],
    old_pos: u64,
    new_pos: u64,
    length: u64,
    last_old_end: u64,
    last_new_end: u64,
}

impl<'a> Covers<'a> {
    #[inline]
    fn new(cache: &'a [u8]) -> Self {
        Self {
            cache,
            old_pos: 0,
            new_pos: 0,
            length: 0,
            last_old_end: 0,
            last_new_end: 0,
        }
    }

    #[inline]
    fn has_next(&self) -> bool {
        !self.cache.is_empty()
    }

    #[inline]
    fn next(&mut self) -> std::io::Result<()> {
        let sign_neg = (self.cache[0] >> 7) != 0;
        self.last_old_end = self.old_pos.wrapping_add(self.length);
        self.last_new_end = self.new_pos.wrapping_add(self.length);

        let delta = unpack_uint_with_tag(&mut self.cache, 1)?;
        self.old_pos = if sign_neg {
            self.last_old_end
                .checked_sub(delta)
                .ok_or_else(|| bad("cover oldPos underflow"))?
        } else {
            self.last_old_end
                .checked_add(delta)
                .ok_or_else(|| bad("cover oldPos overflow"))?
        };

        let inc_new = unpack_uint(&mut self.cache)?;
        self.new_pos = self
            .last_new_end
            .checked_add(inc_new)
            .ok_or_else(|| bad("cover newPos overflow"))?;
        self.length = unpack_uint(&mut self.cache)?;
        Ok(())
    }
}

/// Where the zero/value run-length stream is: it alternates "n bytes of old data pass through
/// unchanged" and "n bytes get a value added", each length read from the code stream when needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rle0State {
    /// Next: read the length of a zero run.
    NeedZeroLen,
    /// Inside a zero run with this many bytes left (always > 0).
    Zero(u64),
    /// Next: read the length of a value run.
    NeedValueLen,
    /// Inside a value run with this many bytes left (always > 0).
    Value(u64),
}

struct Rle0Decoder<'a> {
    code: &'a [u8],
    state: Rle0State,
}

impl<'a> Rle0Decoder<'a> {
    #[inline]
    fn new(code: &'a [u8]) -> Self {
        Self {
            code,
            state: Rle0State::NeedZeroLen,
        }
    }

    fn add(&mut self, data: &mut [u8]) -> std::io::Result<()> {
        let mut dp = 0usize;
        let mut rem = data.len() as u64;
        while rem > 0 {
            match self.state {
                Rle0State::Zero(left) => {
                    // A zero run: the old bytes pass through unchanged.
                    let take = left.min(rem);
                    dp += take as usize;
                    rem -= take;
                    self.state = if take == left {
                        Rle0State::NeedValueLen
                    } else {
                        Rle0State::Zero(left - take)
                    };
                }
                Rle0State::Value(left) => {
                    let take = left.min(rem) as usize;
                    let src = &self.code[..take];
                    let dst = &mut data[dp..dp + take];
                    for i in 0..take {
                        dst[i] = dst[i].wrapping_add(src[i]);
                    }
                    self.code = &self.code[take..];
                    dp += take;
                    rem -= take as u64;
                    self.state = if take as u64 == left {
                        Rle0State::NeedZeroLen
                    } else {
                        Rle0State::Value(left - take as u64)
                    };
                }
                Rle0State::NeedZeroLen => {
                    let n = unpack_uint(&mut self.code)?;
                    self.state = if n == 0 {
                        Rle0State::NeedValueLen
                    } else {
                        Rle0State::Zero(n)
                    };
                }
                Rle0State::NeedValueLen => {
                    let n = unpack_uint(&mut self.code)?;
                    if n > self.code.len() as u64 {
                        return Err(bad("rle0: value run exceeds code buffer"));
                    }
                    self.state = if n == 0 {
                        Rle0State::NeedZeroLen
                    } else {
                        Rle0State::Value(n)
                    };
                }
            }
        }
        Ok(())
    }
}

fn add_old_with_rle0(
    out: &mut dyn Write,
    rle0: &mut Rle0Decoder,
    old: &mut dyn OldSource,
    mut old_pos: u64,
    mut len: u64,
    io_buf: &mut [u8],
) -> std::io::Result<()> {
    while len > 0 {
        let step = (io_buf.len() as u64).min(len) as usize;
        let chunk = &mut io_buf[..step];
        old.read_at(old_pos, chunk)?;
        rle0.add(chunk)?;
        out.write_all(chunk)?;
        old_pos += step as u64;
        len -= step as u64;
    }
    Ok(())
}

fn copy_from_diff(
    diff: &mut dyn Read,
    out: &mut dyn Write,
    mut n: u64,
    io_buf: &mut [u8],
) -> std::io::Result<()> {
    while n > 0 {
        let take = (io_buf.len() as u64).min(n) as usize;
        diff.read_exact(&mut io_buf[..take])?;
        out.write_all(&io_buf[..take])?;
        n -= take as u64;
    }
    Ok(())
}

pub(crate) fn patch_step_loop(
    diff: &mut dyn Read,
    out: &mut dyn Write,
    old: &mut dyn OldSource,
    mut cover_count: u64,
    step_buf: &mut [u8],
    io_buf: &mut [u8],
    written: &mut u64,
) -> std::io::Result<()> {
    let step_mem_size = step_buf.len() as u64;
    let old_size = old.size();

    while cover_count > 0 {
        let buf_cover_size = read_packed_uint(diff)?;
        let buf_rle_size = read_packed_uint(diff)?;
        if buf_cover_size > step_mem_size
            || buf_rle_size > step_mem_size
            || buf_cover_size + buf_rle_size > step_mem_size
        {
            return Err(bad("step buffers exceed stepMemSize"));
        }
        let step_end = (buf_cover_size + buf_rle_size) as usize;
        diff.read_exact(&mut step_buf[..step_end])?;

        let (covers_cache, rle_cache) = step_buf[..step_end].split_at(buf_cover_size as usize);
        let mut covers = Covers::new(covers_cache);
        let mut rle0 = Rle0Decoder::new(rle_cache);

        while covers.has_next() {
            covers.next()?;
            if cover_count == 0 {
                return Err(bad("more covers encoded than coverCount"));
            }

            if covers.new_pos > covers.last_new_end {
                // Bytes with no match in old data: taken verbatim from the diff stream.
                let gap = covers.new_pos - covers.last_new_end;
                copy_from_diff(diff, out, gap, io_buf)?;
                *written += gap;
            }

            cover_count -= 1;
            if covers.length > 0 {
                if covers.old_pos > old_size || covers.length > old_size - covers.old_pos {
                    return Err(bad("cover reads past end of old data"));
                }
                add_old_with_rle0(out, &mut rle0, old, covers.old_pos, covers.length, io_buf)?;
                *written += covers.length;
            } else if cover_count != 0 {
                // A zero-length cover is only legal as the final one.
                return Err(bad("zero-length cover before the last cover"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // The decoder as it was before `Rle0State` existed, kept verbatim as the oracle.
    mod reference {
        use super::{bad, unpack_uint};
        pub(super) struct RefRle0<'a> {
            pub(super) code: &'a [u8],
            len0: u64,
            lenv: u64,
            need_decode0: bool,
        }

        impl<'a> RefRle0<'a> {
            #[inline]
            pub(super) fn new(code: &'a [u8]) -> Self {
                Self {
                    code,
                    len0: 0,
                    lenv: 0,
                    need_decode0: true,
                }
            }

            pub(super) fn add(&mut self, data: &mut [u8]) -> std::io::Result<()> {
                let mut dp = 0usize;
                let mut rem = data.len() as u64;
                while rem > 0 {
                    if self.len0 > 0 {
                        // A zero run: the old bytes pass through unchanged.
                        let take = self.len0.min(rem);
                        self.len0 -= take;
                        dp += take as usize;
                        rem -= take;
                    } else if self.lenv > 0 {
                        let take = self.lenv.min(rem) as usize;
                        let src = &self.code[..take];
                        let dst = &mut data[dp..dp + take];
                        for i in 0..take {
                            dst[i] = dst[i].wrapping_add(src[i]);
                        }
                        self.code = &self.code[take..];
                        self.lenv -= take as u64;
                        dp += take;
                        rem -= take as u64;
                    } else if self.need_decode0 {
                        self.need_decode0 = false;
                        self.len0 = unpack_uint(&mut self.code)?;
                    } else {
                        self.need_decode0 = true;
                        let lenv = unpack_uint(&mut self.code)?;
                        if lenv > self.code.len() as u64 {
                            return Err(bad("rle0: value run exceeds code buffer"));
                        }
                        self.lenv = lenv;
                    }
                }
                Ok(())
            }
        }
    }

    fn pack_uint(out: &mut Vec<u8>, mut v: u64) {
        let mut groups = vec![(v & 0x7F) as u8];
        v >>= 7;
        while v > 0 {
            groups.push((v & 0x7F) as u8 | 0x80);
            v >>= 7;
        }
        groups.reverse();
        out.extend_from_slice(&groups);
    }

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
        fn below(&mut self, n: u64) -> u64 {
            if n == 0 { 0 } else { self.next() % n }
        }
    }

    /// Random alternating zero/value runs, sometimes empty, sometimes cut short or corrupted.
    fn code_stream(rng: &mut Lcg) -> Vec<u8> {
        let mut code = Vec::new();
        for _ in 0..rng.below(12) {
            pack_uint(
                &mut code,
                if rng.below(4) == 0 { 0 } else { rng.below(300) },
            );
            let n = if rng.below(4) == 0 { 0 } else { rng.below(200) };
            pack_uint(&mut code, n);
            for _ in 0..n {
                code.push(rng.next() as u8);
            }
        }
        match rng.below(6) {
            0 if !code.is_empty() => {
                let cut = rng.below(code.len() as u64) as usize;
                code.truncate(cut);
            }
            1 if !code.is_empty() => {
                let i = rng.below(code.len() as u64) as usize;
                code[i] ^= 0x80;
            }
            _ => {}
        }
        code
    }

    #[test]
    fn rle0_state_machine_matches_the_previous_implementation() {
        let mut rng = Lcg(42);
        let mut compared = 0;
        for _ in 0..4000 {
            let code = code_stream(&mut rng);
            let total = rng.below(1500) as usize;
            let base: Vec<u8> = (0..total).map(|_| rng.next() as u8).collect();

            let mut a = reference::RefRle0::new(&code);
            let mut b = Rle0Decoder::new(&code);
            let (mut out_a, mut out_b) = (base.clone(), base.clone());
            let mut pos = 0usize;
            while pos < total {
                let step = ((rng.below(90) + 1) as usize).min(total - pos);
                let ra = a.add(&mut out_a[pos..pos + step]);
                let rb = b.add(&mut out_b[pos..pos + step]);
                assert_eq!(ra.is_ok(), rb.is_ok(), "result differs at {pos}");
                if ra.is_err() {
                    break;
                }
                assert!(
                    out_a[pos..pos + step] == out_b[pos..pos + step],
                    "bytes differ at {pos}"
                );
                assert_eq!(a.code.len(), b.code.len(), "code cursor differs at {pos}");
                pos += step;
                compared += 1;
            }
        }
        assert!(
            compared > 10_000,
            "the generator must exercise many chunks, got {compared}"
        );
    }

    #[test]
    fn rle0_adds_values_only_inside_value_runs() {
        // 2 zero, 3 value (+1,+2,+3), then 1 zero and an empty value run, then 2 zero.
        let mut code = Vec::new();
        pack_uint(&mut code, 2);
        pack_uint(&mut code, 3);
        code.extend_from_slice(&[1, 2, 3]);
        pack_uint(&mut code, 1);
        pack_uint(&mut code, 0);
        pack_uint(&mut code, 2);
        let mut d = Rle0Decoder::new(&code);
        let mut data = [10u8; 8];
        d.add(&mut data).unwrap();
        assert_eq!(data, [10, 10, 11, 12, 13, 10, 10, 10]);
    }
}
