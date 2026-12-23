//! Layer 1. Byte-level reading shared by every format.
//! * `BinaryExtensions`: 7-bit varints (`read_long_7bit*`). 64-bit digests are stored as varints and read
//!   through `i64` wraparound; do not "fix" them to non-negative. A varint wider than 64 bits is an error.
//! * `CombinedStream`: several files presented as one seekable stream (old/new file sets of directory diffs).

use crate::utils::types::{CombinedStream, NewFileCombinedStream, PairIndexReference};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

impl<T: Read> BinaryExtensions for T {}

pub(crate) trait BinaryExtensions: Read {
    fn read_boolean(&mut self) -> std::io::Result<bool> {
        let mut b = [0u8; 1];
        self.read_exact(&mut b)?;
        Ok(b[0] != 0)
    }

    fn read_string_to_null(&mut self, max_len: usize) -> std::io::Result<String> {
        let mut buf = Vec::with_capacity(64);
        let mut byte = [0u8; 1];
        loop {
            let n = self.read(&mut byte)?;
            if n == 0 || byte[0] == 0 {
                break;
            }
            if buf.len() >= max_len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "string is missing its terminator",
                ));
            }
            buf.push(byte[0]);
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    fn read_int_7bit(&mut self) -> std::io::Result<i32> {
        self.read_int_7bit_tagged(0, 0)
    }

    fn read_int_7bit_tagged(&mut self, tag_bit: u8, prev_byte: u8) -> std::io::Result<i32> {
        let code = if tag_bit != 0 {
            prev_byte
        } else {
            let mut b = [0u8; 1];
            self.read_exact(&mut b)?;
            b[0]
        };
        let mask = (1u8 << (7 - tag_bit)).wrapping_sub(1);
        let mut value = (code & mask) as i32;

        if (code & (1 << (7 - tag_bit))) == 0 {
            return Ok(value);
        }
        loop {
            if (value >> (4 * 4 - 7)) != 0 {
                return Ok(0);
            }
            let mut b = [0u8; 1];
            self.read_exact(&mut b)?;
            let code = b[0];
            value = (value << 7) | ((code & 0x7F) as i32);
            if (code & 0x80) == 0 {
                break;
            }
        }
        Ok(value)
    }

    fn read_long_7bit(&mut self) -> std::io::Result<i64> {
        self.read_long_7bit_tagged(0, 0)
    }

    fn read_long_7bit_tagged(&mut self, tag_bit: u8, prev_byte: u8) -> std::io::Result<i64> {
        let code = if tag_bit != 0 {
            prev_byte
        } else {
            let mut b = [0u8; 1];
            self.read_exact(&mut b)?;
            b[0]
        };
        let mask = (1u8 << (7 - tag_bit)).wrapping_sub(1);
        let mut value = (code & mask) as i64;
        if (code & (1 << (7 - tag_bit))) == 0 {
            return Ok(value);
        }
        loop {
            if (value >> (8 * 8 - 7)) != 0 {
                return Err(varint_overflow());
            }
            let mut b = [0u8; 1];
            self.read_exact(&mut b)?;
            let code = b[0];
            value = (value << 7) | ((code & 0x7F) as i64);
            if (code & 0x80) == 0 {
                break;
            }
        }
        Ok(value)
    }

    fn get_longs_from_stream(
        &mut self,
        count: usize,
        check_count: Option<i64>,
    ) -> std::io::Result<Vec<i64>> {
        let mut out = Vec::with_capacity(crate::safety::prealloc(count as u64));
        let mut back_value = -1i64;

        for i in 0..count {
            let num = self.read_long_7bit()?;
            back_value += 1 + num;
            if let Some(max_val) = check_count
                && (back_value < 0 || back_value >= max_val)
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "[get_longs_from_stream] Invalid back value at {i}, expected max {max_val}"
                    ),
                ));
            }
            out.push(back_value);
        }
        Ok(out)
    }

    fn get_longs_from_stream_absolute(&mut self, count: usize) -> std::io::Result<Vec<i64>> {
        let mut out = Vec::with_capacity(crate::safety::prealloc(count as u64));
        for _ in 0..count {
            out.push(self.read_long_7bit()?);
        }
        Ok(out)
    }

    fn get_pair_index_reference_from_stream(
        &mut self,
        pair_count: usize,
        check_end_new: i64,
        check_end_old: i64,
    ) -> std::io::Result<Vec<PairIndexReference>> {
        let mut result = Vec::with_capacity(crate::safety::prealloc(pair_count as u64));
        let mut back_new = -1i64;
        let mut back_old = -1i64;

        for i in 0..pair_count {
            let inc_new = self.read_long_7bit()?;
            back_new += 1 + inc_new;
            if back_new < 0 || back_new >= check_end_new {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Invalid new index at {i} with value {back_new}"),
                ));
            }

            let mut sign = [0u8; 1];
            self.read_exact(&mut sign)?;
            let p_sign = sign[0];
            let inc_old = self.read_long_7bit_tagged(1, p_sign)?;

            if (p_sign >> 7) == 0 {
                back_old += 1 + inc_old;
            } else {
                back_old = back_old + 1 - inc_old;
            }
            if back_old < 0 || back_old >= check_end_old {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Invalid old index at {i} with value {back_old}"),
                ));
            }
            result.push(PairIndexReference {
                new_index: back_new,
                old_index: back_old,
            });
        }
        Ok(result)
    }

    fn get_paths_from_stream(
        &mut self,
        buf_size: usize,
        count: usize,
    ) -> std::io::Result<Vec<String>> {
        let mut buffer = crate::safety::zeroed(buf_size as u64, "path table")?;
        self.read_exact(&mut buffer)?;

        let mut paths = Vec::with_capacity(crate::safety::prealloc(count as u64));
        let mut cur_start = 0usize;
        for (i, &b) in buffer.iter().enumerate() {
            if b == 0 {
                let s = String::from_utf8_lossy(&buffer[cur_start..i]).into_owned();
                paths.push(s);
                cur_start = i + 1;
                if paths.len() == count {
                    break;
                }
            }
        }
        while paths.len() < count {
            paths.push(String::new());
        }
        Ok(paths)
    }
}

/// A varint wider than 64 bits cannot come from a valid diff. It used to decode as `0`, which turned
/// corruption into plausible-looking sizes and counts; it is an error now.
fn varint_overflow() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "varint does not fit in 64 bits",
    )
}

pub(crate) fn read_long_7bit_from_slice(
    buf: &[u8],
    offset: &mut usize,
    tag_bit: u8,
    prev_byte: u8,
) -> std::io::Result<i64> {
    fn next(buf: &[u8], offset: &mut usize) -> std::io::Result<u8> {
        let b = *buf.get(*offset).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "cover buffer ended early",
            )
        })?;
        *offset += 1;
        Ok(b)
    }
    let code = if tag_bit != 0 {
        prev_byte
    } else {
        next(buf, offset)?
    };
    let mask = (1u8 << (7 - tag_bit)).wrapping_sub(1);
    let mut value = (code & mask) as i64;
    if (code & (1 << (7 - tag_bit))) == 0 {
        return Ok(value);
    }
    loop {
        if (value >> (8 * 8 - 7)) != 0 {
            return Err(varint_overflow());
        }
        let code = next(buf, offset)?;
        value = (value << 7) | ((code & 0x7F) as i64);
        if (code & 0x80) == 0 {
            break;
        }
    }
    Ok(value)
}

impl CombinedStream {
    pub fn new(streams: Vec<File>) -> std::io::Result<Self> {
        if streams.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "streams cannot be empty",
            ));
        }
        let mut start_positions = Vec::with_capacity(streams.len());
        let mut total_len = 0u64;
        for stream in &streams {
            start_positions.push(total_len);
            total_len += stream.metadata()?.len();
        }
        Ok(Self {
            streams,
            start_positions,
            position: 0,
            index: 0,
            total_length: total_len,
        })
    }

    pub fn from_new_files(new_streams: Vec<NewFileCombinedStream>) -> std::io::Result<Self> {
        if new_streams.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "streams cannot be empty",
            ));
        }
        let mut streams = Vec::with_capacity(new_streams.len());
        let mut start_positions = Vec::with_capacity(new_streams.len());
        let mut total_len = 0u64;
        for s in &new_streams {
            s.file.set_len(s.size)?;
            start_positions.push(total_len);
            total_len += s.size;
            streams.push(s.file.try_clone()?);
        }
        Ok(Self {
            streams,
            start_positions,
            position: 0,
            index: 0,
            total_length: total_len,
        })
    }

    pub fn length(&self) -> u64 {
        self.total_length
    }

    fn update_index(&mut self) -> std::io::Result<()> {
        if self.position == self.total_length {
            self.index = self.streams.len() - 1;
            return Ok(());
        }
        while self.index > 0 && self.position < self.start_positions[self.index] {
            self.index -= 1;
        }
        while self.index + 1 < self.streams.len() {
            let cur_end =
                self.start_positions[self.index] + self.streams[self.index].metadata()?.len();
            if self.position >= cur_end {
                self.index += 1;
            } else {
                break;
            }
        }
        Ok(())
    }
}

impl Read for CombinedStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let mut result = 0usize;
        let mut remaining = buffer.len();
        let mut offset = 0;

        while remaining > 0 {
            let cur_len = self.streams[self.index].metadata()?.len();
            let pos_in_stream = self.position - self.start_positions[self.index];
            if pos_in_stream >= cur_len {
                if self.index + 1 < self.streams.len() {
                    self.index += 1;
                    continue;
                } else {
                    break;
                }
            }
            self.streams[self.index].seek(SeekFrom::Start(pos_in_stream))?;
            let bytes_available = (cur_len - pos_in_stream) as usize;
            let to_read = bytes_available.min(remaining);
            let n = self.streams[self.index].read(&mut buffer[offset..offset + to_read])?;
            if n == 0 {
                break;
            }
            result += n;
            offset += n;
            remaining -= n;
            self.position += n as u64;
            if remaining > 0 && self.index + 1 < self.streams.len() {
                self.index += 1;
            }
        }
        Ok(result)
    }
}

impl Write for CombinedStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let mut total = 0usize;
        let mut remaining = buffer.len();
        let mut offset = 0;

        while remaining > 0 {
            let cur_len = self.streams[self.index].metadata()?.len();
            let pos_in_stream = self.position - self.start_positions[self.index];
            if pos_in_stream >= cur_len {
                if self.index + 1 < self.streams.len() {
                    self.index += 1;
                    continue;
                } else {
                    break;
                }
            }
            self.streams[self.index].seek(SeekFrom::Start(pos_in_stream))?;
            let capacity = (cur_len - pos_in_stream) as usize;
            let to_write = capacity.min(remaining);
            self.streams[self.index].write_all(&buffer[offset..offset + to_write])?;
            total += to_write;
            offset += to_write;
            remaining -= to_write;
            self.position += to_write as u64;
            if remaining > 0 && self.index + 1 < self.streams.len() {
                self.index += 1;
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        for s in &mut self.streams {
            s.flush()?;
        }
        Ok(())
    }
}

impl Seek for CombinedStream {
    fn seek(&mut self, origin: SeekFrom) -> std::io::Result<u64> {
        let new_pos = match origin {
            SeekFrom::Start(offset) => offset,
            SeekFrom::Current(offset) => {
                let v = self.position as i64 + offset;
                if v < 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "seek before start",
                    ));
                }
                v as u64
            }
            SeekFrom::End(offset) => {
                let v = self.total_length as i64 + offset;
                if v < 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "seek before start",
                    ));
                }
                v as u64
            }
        };
        if new_pos > self.total_length {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek beyond end",
            ));
        }
        self.position = new_pos;
        self.update_index()?;
        Ok(self.position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Packs `v` MSB-first in 7-bit groups with a continuation bit, the way the KrDiff creator does.
    fn pack(v: u64) -> Vec<u8> {
        let mut groups = vec![(v & 0x7F) as u8];
        let mut v = v >> 7;
        while v > 0 {
            groups.push((v & 0x7F) as u8);
            v >>= 7;
        }
        groups.reverse();
        let last = groups.len() - 1;
        for g in &mut groups[..last] {
            *g |= 0x80;
        }
        groups
    }

    #[test]
    fn full_64_bit_values_round_trip_through_the_i64_reader() {
        // KrDiff stores 64-bit digests this way; callers cast the i64 back with `as u64`.
        for v in [
            0u64,
            1,
            127,
            128,
            1 << 56,
            (1 << 63) - 1,
            1 << 63,
            u64::MAX,
            0xDEAD_BEEF_CAFE_F00D,
        ] {
            let bytes = pack(v);
            assert_eq!(
                Cursor::new(&bytes).read_long_7bit().unwrap() as u64,
                v,
                "stream, value {v:#x}"
            );
            let mut off = 0;
            assert_eq!(
                read_long_7bit_from_slice(&bytes, &mut off, 0, 0).unwrap() as u64,
                v,
                "slice, value {v:#x}"
            );
            assert_eq!(off, bytes.len());
        }
    }

    #[test]
    fn a_varint_wider_than_64_bits_is_an_error_not_zero() {
        let too_long = [0xFFu8; 12];
        let e = Cursor::new(&too_long[..]).read_long_7bit().unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
        let mut off = 0;
        let e = read_long_7bit_from_slice(&too_long, &mut off, 0, 0).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_truncated_varint_is_unexpected_eof() {
        let e = Cursor::new(&[0x81u8][..]).read_long_7bit().unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof);
    }
}
