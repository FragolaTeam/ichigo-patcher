//! Parser for the `HDIFFW26` head (the part of a W26 diff that precedes the window data).
//!
//! Lives next to `header.rs`, below the format modules, so header parsing never depends on `w26.rs`.

use std::io::{Error, ErrorKind, Read, Seek, SeekFrom};

use crate::utils::patch::step_engine::unpack_uint;
use crate::utils::types::{W26_MAGIC, WindowDiffInfo};

const HEAD_MAX_SIZE: usize = 4096;
/// Largest `windowMetaCount` a head may declare; `w26.rs` sizes its metadata ring with it.
pub(crate) const MAX_WINDOW_META_COUNT: u64 = 64;
const STEP_MEM_SIZE_SAFE_LIMIT: u64 = 4 << 20;

pub(crate) fn bad(msg: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidData, msg.into())
}

/// `Ok(None)` when the stream does not start with the W26 magic at `diff_info_pos`.
pub(crate) fn parse<R: Read + Seek>(
    sr: &mut R,
    diff_info_pos: u64,
) -> std::io::Result<Option<WindowDiffInfo>> {
    const PREFIX: usize = 10; // magic + 2 little-endian length bytes

    sr.seek(SeekFrom::Start(diff_info_pos))?;
    let mut prefix = [0u8; PREFIX];
    if sr.read_exact(&mut prefix).is_err() {
        return Ok(None);
    }
    if &prefix[..8] != W26_MAGIC {
        return Ok(None);
    }

    let head_remaining = prefix[8] as usize | ((prefix[9] as usize) << 8);
    if head_remaining + PREFIX > HEAD_MAX_SIZE {
        return Err(bad("[HDIFFW26] head size exceeds the maximum"));
    }

    let mut head = vec![0u8; PREFIX + head_remaining];
    head[..PREFIX].copy_from_slice(&prefix);
    sr.read_exact(&mut head[PREFIX..])?;

    let mut info = WindowDiffInfo {
        window_data_pos: (PREFIX + head_remaining) as u64,
        ..Default::default()
    };

    let mut p: &[u8] = &head[PREFIX..];
    info.compress_type = read_type_end(&mut p, b'&')?;
    info.checksum_type = read_type_end(&mut p, 0)?;

    info.compressed_size = unpack_uint(&mut p)?;
    info.uncompressed_size = unpack_uint(&mut p)?;
    info.new_data_size = unpack_uint(&mut p)?;
    info.old_data_size = unpack_uint(&mut p)?;
    info.cover_count = unpack_uint(&mut p)?;
    info.window_count = unpack_uint(&mut p)?;
    info.window_meta_count = unpack_uint(&mut p)?;
    info.max_step_mem_size = unpack_uint(&mut p)?;
    info.max_sub_cover_count = unpack_uint(&mut p)?;
    info.max_window_old_size = unpack_uint(&mut p)?;
    info.checksum_byte_size = unpack_uint(&mut p)?;
    info.extra_data_size = unpack_uint(&mut p)?;

    // Whatever sits between here and the checksum block is reserved and skipped.
    info.other_info_pos = (head.len() - p.len()) as u64;
    if info.other_info_pos + info.checksum_byte_size * 3 > info.window_data_pos {
        return Err(bad("[HDIFFW26] head too small for the checksum block"));
    }
    info.other_info_end_pos = info.window_data_pos - info.checksum_byte_size * 3;

    validate(&info)?;
    info.head = head;
    Ok(Some(info))
}

fn validate(info: &WindowDiffInfo) -> std::io::Result<()> {
    if info.window_meta_count > MAX_WINDOW_META_COUNT || info.window_meta_count < 2 {
        return Err(bad("[HDIFFW26] windowMetaCount out of range"));
    }
    if info.window_meta_count & (info.window_meta_count - 1) != 0 {
        return Err(bad("[HDIFFW26] windowMetaCount is not a power of two"));
    }
    let has_type = !info.checksum_type.is_empty();
    if has_type != (info.checksum_byte_size != 0) {
        return Err(bad("[HDIFFW26] checksum type and byte size disagree"));
    }
    if info.max_window_old_size > info.old_data_size {
        return Err(bad("[HDIFFW26] maxWindowOldSize exceeds oldDataSize"));
    }
    if info.max_window_old_size > 0 && info.window_count == 0 {
        return Err(bad(
            "[HDIFFW26] windowCount is zero but windows carry old data",
        ));
    }
    if info.compressed_size > info.uncompressed_size {
        return Err(bad("[HDIFFW26] compressedSize exceeds uncompressedSize"));
    }
    if info.max_step_mem_size > info.new_data_size + STEP_MEM_SIZE_SAFE_LIMIT
        || info.max_step_mem_size > info.uncompressed_size + STEP_MEM_SIZE_SAFE_LIMIT
    {
        return Err(bad("[HDIFFW26] maxStepMemSize is implausibly large"));
    }
    Ok(())
}

fn read_type_end(p: &mut &[u8], end: u8) -> std::io::Result<String> {
    let pos = p
        .iter()
        .position(|&b| b == end)
        .ok_or_else(|| bad("[HDIFFW26] unterminated type string in head"))?;
    let s = std::str::from_utf8(&p[..pos])
        .map_err(|_| bad("[HDIFFW26] type string is not valid UTF-8"))?
        .to_string();
    *p = &p[pos + 1..];
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A hand-built head: `zstd&crc32\0`, then twelve packed values, then 3 checksums of 4 bytes.
    fn head(meta_count: u8) -> Vec<u8> {
        let mut body = b"zstd&crc32\0".to_vec();
        //          compressed, uncompressed, new, old, covers, windows, meta, step_mem, sub_covers, max_old, cksum_size, extra
        body.extend_from_slice(&[5, 9, 100, 80, 3, 2, meta_count, 50, 4, 60, 4, 0]);
        body.extend_from_slice(&[0xAA; 12]); // old / new / diff digests
        let mut v = b"HDIFFW26".to_vec();
        v.extend_from_slice(&(body.len() as u16).to_le_bytes());
        v.extend_from_slice(&body);
        v
    }

    #[test]
    fn parses_every_field_of_a_valid_head() {
        let bytes = head(2);
        let info = parse(&mut Cursor::new(&bytes), 0)
            .unwrap()
            .expect("W26 head");
        assert_eq!(
            (info.compress_type.as_str(), info.checksum_type.as_str()),
            ("zstd", "crc32")
        );
        assert_eq!((info.compressed_size, info.uncompressed_size), (5, 9));
        assert_eq!((info.new_data_size, info.old_data_size), (100, 80));
        assert_eq!(
            (info.cover_count, info.window_count, info.window_meta_count),
            (3, 2, 2)
        );
        assert_eq!(
            (
                info.max_step_mem_size,
                info.max_sub_cover_count,
                info.max_window_old_size
            ),
            (50, 4, 60)
        );
        assert_eq!((info.checksum_byte_size, info.extra_data_size), (4, 0));
        assert_eq!(info.window_data_pos as usize, bytes.len());
        assert_eq!(info.other_info_pos as usize, 10 + 11 + 12);
        assert_eq!(info.other_info_end_pos as usize, bytes.len() - 12);
        assert_eq!(info.stored_checksum_new(), &[0xAA; 4]);
        assert_eq!(info.head, bytes);
    }

    #[test]
    fn honours_the_offset_and_other_magic_is_not_w26() {
        let mut bytes = vec![0u8; 7];
        bytes.extend_from_slice(&head(2));
        assert!(parse(&mut Cursor::new(&bytes), 7).unwrap().is_some());
        assert!(parse(&mut Cursor::new(&bytes), 0).unwrap().is_none());
        assert!(
            parse(&mut Cursor::new(b"HDIFF13&zstd\0".to_vec()), 0)
                .unwrap()
                .is_none()
        );
        assert!(parse(&mut Cursor::new(Vec::new()), 0).unwrap().is_none());
    }

    #[test]
    fn rejects_inconsistent_or_truncated_heads() {
        for meta in [0u8, 1, 3, 65] {
            // out of range, below 2, or not a power of two
            let r = parse(&mut Cursor::new(&head(meta)), 0);
            assert!(
                r.is_err(),
                "windowMetaCount {meta} must be rejected, got {r:?}"
            );
        }
        let bytes = head(2);
        for cut in 11..bytes.len() {
            // A shorter file either cannot hold the declared head (error) or is not a head at all.
            let r = parse(&mut Cursor::new(&bytes[..cut]), 0);
            assert!(r.is_err(), "cut at {cut} must be an error, got {r:?}");
        }
    }
}
