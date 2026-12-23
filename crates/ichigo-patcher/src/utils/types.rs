//! Layer 1. Data shared across formats: `CompressionMode`, `ChecksumMode`, `HeaderInfo` and its
//! validation, directory reference structs, `CoverHeader`, `WindowDiffInfo` (the W26 head) and the
//! `PatchCore` trait. Plain data and small accessors only; format logic belongs in `utils/patch/*`.

use std::fs::File;
use std::io::{Read, Write};
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CompressionMode {
    #[default]
    Nocomp,
    Zstd,
    Zlib,
    Bz2,
    Lzma,
    Lzma2,
    Unsupported(String),
}

impl CompressionMode {
    /// Whether this build can decode the codec. `Unsupported` is never available.
    pub(crate) fn is_available(&self) -> bool {
        match self {
            CompressionMode::Nocomp => true,
            CompressionMode::Zstd => cfg!(feature = "codec-zstd"),
            CompressionMode::Zlib => cfg!(feature = "codec-zlib"),
            CompressionMode::Bz2 => cfg!(feature = "codec-bzip2"),
            CompressionMode::Lzma | CompressionMode::Lzma2 => cfg!(feature = "codec-lzma"),
            CompressionMode::Unsupported(_) => false,
        }
    }
}

impl FromStr for CompressionMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s.to_lowercase().as_str() {
            "" | "nocomp" => CompressionMode::Nocomp,
            "zstd" => CompressionMode::Zstd,
            "zlib" | "pzlib" => CompressionMode::Zlib,
            "bz2" | "bzip2" | "pbz2" | "pbzip2" => CompressionMode::Bz2,
            "lzma" => CompressionMode::Lzma,
            "lzma2" => CompressionMode::Lzma2,
            _ => CompressionMode::Unsupported(s.to_string()),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum ChecksumMode {
    #[default]
    Nochecksum,
    Crc32,
    Adler32,
    Adler64,
    Fadler32,
    Fadler64,
    Fadler128,
    Md5,
    Sha1,
    Sha256,
    Sha512,
    Blake3,
    Xxh3,
    Xxh128,
    Unsupported(String),
}

impl FromStr for ChecksumMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s.to_lowercase().as_str() {
            "" | "nochecksum" => ChecksumMode::Nochecksum,
            "crc32" => ChecksumMode::Crc32,
            "adler32" => ChecksumMode::Adler32,
            "adler64" => ChecksumMode::Adler64,
            "fadler32" => ChecksumMode::Fadler32,
            "fadler64" => ChecksumMode::Fadler64,
            "fadler128" => ChecksumMode::Fadler128,
            "md5" => ChecksumMode::Md5,
            "sha1" => ChecksumMode::Sha1,
            "sha256" => ChecksumMode::Sha256,
            "sha512" => ChecksumMode::Sha512,
            "blake3" => ChecksumMode::Blake3,
            "xxh3" => ChecksumMode::Xxh3,
            "xxh128" => ChecksumMode::Xxh128,
            _ => ChecksumMode::Unsupported(s.to_string()),
        })
    }
}

/// Which patch payload a header describes. Derived from the header fields in one place so every
/// caller dispatches the same way: a window diff wins over the single-compressed flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayloadKind {
    /// Classic four-clip stream diff (`HDIFF13`).
    Hdiff13,
    /// Single-compressed step diff (`HDIFFSF20`).
    Sf20,
    /// Window diff (`HDIFFW26`).
    W26,
}

#[derive(Debug, Clone, Default)]
pub struct HeaderInfo {
    pub comp_mode: CompressionMode,
    pub checksum_mode: ChecksumMode,
    pub is_input_dir: bool,
    pub is_output_dir: bool,
    pub is_single_compressed_diff: bool,
    pub patch_path: String,
    pub header_magic: String,
    pub step_mem_size: i64,
    pub dir_data_is_compressed: bool,
    pub old_data_size: i64,
    pub new_data_size: i64,
    pub compressed_count: i64,
    pub single_chunk_info: DiffSingleChunkInfo,
    pub chunk_info: DiffChunkInfo,
    pub(crate) window_diff_info: Option<WindowDiffInfo>,
}

impl HeaderInfo {
    pub(crate) fn payload_kind(&self) -> PayloadKind {
        if self.window_diff_info.is_some() {
            PayloadKind::W26
        } else if self.is_single_compressed_diff {
            PayloadKind::Sf20
        } else {
            PayloadKind::Hdiff13
        }
    }

    /// Whether any section of the diff is really stored compressed. A header may *name* a codec
    /// while every section is stored raw (that decodes without the codec), so the codec is only
    /// required when a section's compressed size is non-zero, exactly as `get_clip_stream` decides.
    pub(crate) fn uses_compression(&self, reference: &DataReferenceInfo) -> bool {
        let ci = &self.chunk_info;
        reference.head_data_compressed_size > 0
            || self.single_chunk_info.compressed_size > 0
            || self
                .window_diff_info
                .as_ref()
                .is_some_and(|w| w.compressed_size > 0)
            || ci.compress_cover_buf_size > 0
            || ci.compress_rle_ctrl_buf_size > 0
            || ci.compress_rle_code_buf_size > 0
            || ci.compress_new_data_diff_size > 0
    }

    /// Invariants of a parsed header. Sizes and counts travel as `i64` (varints decode to signed
    /// values), but a valid diff never has a negative one; `DiffInfo` and the patchers rely on that.
    pub(crate) fn validate(&self) -> Result<(), crate::Error> {
        for (name, value) in [
            ("old size", self.old_data_size),
            ("new size", self.new_data_size),
            ("cover count", self.chunk_info.cover_count),
        ] {
            if value < 0 {
                return Err(crate::Error::InvalidPatch(format!(
                    "[Header] {name} is negative ({value}); the diff is corrupt"
                )));
            }
        }
        Ok(())
    }

    /// `parsed_as_dir` is what `Header::try_parse_header_info` returned.
    pub(crate) fn is_directory_patch(&self, parsed_as_dir: bool) -> bool {
        parsed_as_dir && self.is_input_dir && self.is_output_dir
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DataReferenceInfo {
    pub input_dir_count: i64,
    pub input_ref_file_count: i64,
    pub input_ref_file_size: i64,
    pub input_sum_size: i64,
    pub output_dir_count: i64,
    pub output_ref_file_count: i64,
    pub output_ref_file_size: i64,
    pub output_sum_size: i64,
    pub same_file_pair_count: i64,
    pub same_file_size: i64,
    pub new_execute_count: i32,
    pub private_reserved_data_size: i64,
    pub private_extern_data_size: i64,
    pub private_extern_data_offset: i64,
    pub extern_data_offset: i64,
    pub extern_data_size: i64,
    pub compress_size_begin_pos: i64,
    pub checksum_byte_size: u8,
    pub checksum_offset: i64,
    pub checksums: Vec<u8>,
    pub head_data_size: i64,
    pub head_data_offset: i64,
    pub head_data_compressed_size: i64,
    pub hdiff_data_offset: i64,
    pub hdiff_data_size: i64,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DiffSingleChunkInfo {
    pub uncompressed_size: i64,
    pub compressed_size: i64,
    pub diff_data_pos: i64,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DiffChunkInfo {
    pub types_end_pos: i64,
    pub cover_count: i64,
    pub compress_size_begin_pos: i64,
    pub cover_buf_size: i64,
    pub compress_cover_buf_size: i64,
    pub rle_ctrl_buf_size: i64,
    pub compress_rle_ctrl_buf_size: i64,
    pub rle_code_buf_size: i64,
    pub compress_rle_code_buf_size: i64,
    pub new_data_diff_size: i64,
    pub compress_new_data_diff_size: i64,
    pub head_end_pos: i64,
    pub cover_end_pos: i64,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DirectoryReferencePair {
    pub old_utf8_path_list: Vec<String>,
    pub new_utf8_path_list: Vec<String>,
    pub old_ref_list: Vec<i64>,
    pub new_ref_list: Vec<i64>,
    pub new_ref_size_list: Vec<i64>,
    pub data_same_pair_list: Vec<PairIndexReference>,
    #[allow(dead_code)]
    pub new_execute_list: Vec<i64>,
}

#[derive(Debug, Clone)]
pub(crate) struct PairIndexReference {
    pub(crate) new_index: i64,
    pub(crate) old_index: i64,
}

/// Run still being applied to the output, carried across covers.
///
/// A run is either "add `mem_set_value` to the next `mem_set_length` bytes" (a value of 0 is a
/// pure skip) or "add the next `mem_copy_length` bytes of the RLE code stream"; both are idle when
/// their length is 0, so the default value is the idle state.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RleRefClip {
    pub mem_copy_length: i64,
    pub mem_set_length: i64,
    pub mem_set_value: u8,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CoverHeader {
    pub old_pos: i64,
    pub new_pos: i64,
    pub cover_length: i64,
    /// How many covers follow this one (0 for the last cover).
    pub covers_after: i64,
}

impl CoverHeader {
    pub fn new(old_pos: i64, new_pos: i64, cover_length: i64, covers_after: i64) -> Self {
        Self {
            old_pos,
            new_pos,
            cover_length,
            covers_after,
        }
    }

    #[inline]
    pub fn is_last(&self) -> bool {
        self.covers_after == 0
    }
}

pub(crate) trait PatchCore {
    fn set_directory_reference_pair(&mut self, pair: DirectoryReferencePair);
    fn uncover_buffer_clips_stream(
        &mut self,
        clips: &mut [Box<dyn Read + Send>],
        input_stream: &mut dyn SeekableRead,
        output_stream: &mut dyn Write,
        header_info: &HeaderInfo,
    ) -> std::io::Result<()>;
}

pub(crate) trait SeekableRead: Read + std::io::Seek {}
impl<T: Read + std::io::Seek> SeekableRead for T {}

pub(crate) struct PatchCoreImpl {
    pub path_input: std::path::PathBuf,
    pub path_output: std::path::PathBuf,
    pub dir_reference_pair: Option<DirectoryReferencePair>,
}

pub(crate) struct CombinedStream {
    pub(crate) streams: Vec<File>,
    pub(crate) start_positions: Vec<u64>,
    pub(crate) position: u64,
    pub(crate) index: usize,
    pub(crate) total_length: u64,
}

pub struct NewFileCombinedStream {
    pub(crate) file: File,
    pub(crate) size: u64,
}

/// Magic that opens an `HDIFFW26` head.
pub(crate) const W26_MAGIC: &[u8; 8] = b"HDIFFW26";

#[derive(Debug, Clone, Default)]
pub(crate) struct WindowDiffInfo {
    pub compress_type: String,
    pub checksum_type: String,
    pub new_data_size: u64,
    pub old_data_size: u64,
    pub cover_count: u64,
    pub window_count: u64,
    pub window_meta_count: u64,
    pub max_step_mem_size: u64,
    pub max_sub_cover_count: u64,
    pub max_window_old_size: u64,
    pub checksum_byte_size: u64,
    pub extra_data_size: u64,
    pub uncompressed_size: u64,
    pub compressed_size: u64,
    pub other_info_pos: u64,
    pub other_info_end_pos: u64,
    pub window_data_pos: u64,
    pub head: Vec<u8>,
}

impl WindowDiffInfo {
    fn stored_checksum(&self, index: usize) -> &[u8] {
        let size = self.checksum_byte_size as usize;
        let base = self.window_data_pos as usize - 3 * size + index * size;
        &self.head[base..base + size]
    }

    pub(crate) fn stored_checksum_new(&self) -> &[u8] {
        self.stored_checksum(1)
    }

    #[allow(dead_code)]
    pub(crate) fn stored_checksum_old(&self) -> &[u8] {
        self.stored_checksum(0)
    }
    #[allow(dead_code)]
    pub(crate) fn stored_checksum_diff(&self) -> &[u8] {
        self.stored_checksum(2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_validation_rejects_negative_sizes_and_counts() {
        assert!(HeaderInfo::default().validate().is_ok());
        for field in 0..3 {
            let mut h = HeaderInfo::default();
            match field {
                0 => h.old_data_size = -1,
                1 => h.new_data_size = -1,
                _ => h.chunk_info.cover_count = -1,
            }
            match h.validate() {
                Err(crate::Error::InvalidPatch(m)) => assert!(m.contains("negative"), "{m}"),
                other => panic!("field {field}: expected InvalidPatch, got {other:?}"),
            }
        }
    }
}
