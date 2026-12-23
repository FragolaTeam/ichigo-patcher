//! Layer 1. Opens the decompressor for a `CompressionMode` over a byte range of the diff (`get_clip_stream`,
//! `open_decompressor`). A codec that is not compiled in returns `ErrorKind::Unsupported`, which `Error::from`
//! maps to `Error::Unsupported`; `HDiff::try_apply` checks `is_available` first so nothing is created.

use crate::utils::types::CompressionMode;
use std::fs::File;
use std::io::{BufReader, Cursor, Error, ErrorKind, Read, Seek, SeekFrom, Take};

pub(crate) const IO_BUF_SIZE: usize = 256 * 1024;
#[allow(dead_code)]
const ZSTD_WINDOW_LOG_MAX: u32 = 31;

fn unsupported(what: &str) -> Error {
    Error::new(
        ErrorKind::Unsupported,
        format!("[compression] {what} decompression is not supported"),
    )
}

#[allow(dead_code)]
fn bad(msg: String) -> Error {
    Error::new(ErrorKind::InvalidData, msg)
}

fn clip_reader(mut file: File, start: u64, len: u64) -> std::io::Result<BufReader<Take<File>>> {
    file.seek(SeekFrom::Start(start))?;
    Ok(BufReader::with_capacity(IO_BUF_SIZE, file.take(len)))
}

pub(crate) fn get_clip_stream(
    file: File,
    comp_mode: CompressionMode,
    start: u64,
    length: u64,
    comp_length: u64,
    is_buffered: bool,
) -> std::io::Result<(Box<dyn Read + Send>, u64)> {
    let file_bytes = if comp_length > 0 { comp_length } else { length };

    if comp_length == 0 {
        // Stored: no plugin involved regardless of the declared compress type.
        let reader = clip_reader(file, start, length)?;
        if is_buffered {
            let mut buf = Vec::with_capacity(crate::safety::prealloc(length));
            let mut reader = reader.take(length);
            reader.read_to_end(&mut buf)?;
            return Ok((Box::new(Cursor::new(buf)), file_bytes));
        }
        return Ok((Box::new(reader), file_bytes));
    }

    let reader = clip_reader(file, start, comp_length)?;
    let decoded = open_decompressor(comp_mode, reader, length)?;

    if is_buffered {
        // `take` caps the output: a hostile stream cannot inflate past its declared size.
        let mut buf = Vec::with_capacity(crate::safety::prealloc(length));
        let mut decoded = decoded.take(length);
        decoded.read_to_end(&mut buf)?;
        return Ok((Box::new(Cursor::new(buf)), file_bytes));
    }
    Ok((decoded, file_bytes))
}

/// Builds the decoder chain for `comp_mode`. Shared by the two public wrappers
/// below, which differ only in the trait object they box into.
macro_rules! decoder_chain {
    ($comp_mode:expr, $reader:ident, $uncompressed_len:expr) => {
        match $comp_mode {
            CompressionMode::Nocomp => Ok(Box::new($reader) as _),
            #[cfg(feature = "codec-zstd")]
            CompressionMode::Zstd => {
                let mut decoder = zstd::stream::read::Decoder::new($reader)?;
                decoder.set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(
                    ZSTD_WINDOW_LOG_MAX,
                ))?;
                Ok(Box::new(decoder) as _)
            }
            #[cfg(feature = "codec-zlib")]
            CompressionMode::Zlib => {
                let mut wb = [0u8; 1];
                $reader.read_exact(&mut wb)?;
                let window_bits = wb[0] as i8;
                if !(-15..0).contains(&window_bits) {
                    return Err(bad(format!(
                        "[compression] unsupported zlib windowBits: {}",
                        window_bits
                    )));
                }
                Ok(Box::new(flate2::read::DeflateDecoder::new($reader)) as _)
            }
            #[cfg(feature = "codec-bzip2")]
            CompressionMode::Bz2 => Ok(Box::new(bzip2::read::BzDecoder::new($reader)) as _),
            #[cfg(feature = "codec-lzma")]
            CompressionMode::Lzma => {
                let mut n = [0u8; 1];
                $reader.read_exact(&mut n)?;
                let mut props = vec![0u8; n[0] as usize];
                $reader.read_exact(&mut props)?;

                let mut filters = liblzma::stream::Filters::new();
                filters
                    .lzma1_properties(&props)
                    .map_err(|e| bad(format!("[compression] invalid lzma props: {}", e)))?;
                let stream = liblzma::stream::Stream::new_raw_decoder(&filters)
                    .map_err(|e| bad(format!("[compression] lzma decoder init failed: {}", e)))?;
                Ok(Box::new(
                    liblzma::read::XzDecoder::new_stream($reader, stream).take($uncompressed_len),
                ) as _)
            }
            #[cfg(feature = "codec-lzma")]
            CompressionMode::Lzma2 => {
                let mut prop = [0u8; 1];
                $reader.read_exact(&mut prop)?;

                let mut filters = liblzma::stream::Filters::new();
                filters
                    .lzma2_properties(&prop)
                    .map_err(|e| bad(format!("[compression] invalid lzma2 props: {}", e)))?;
                let stream = liblzma::stream::Stream::new_raw_decoder(&filters)
                    .map_err(|e| bad(format!("[compression] lzma2 decoder init failed: {}", e)))?;
                Ok(Box::new(
                    liblzma::read::XzDecoder::new_stream($reader, stream).take($uncompressed_len),
                ) as _)
            }
            CompressionMode::Unsupported(ref name) => Err(unsupported(name)),
            #[allow(unreachable_patterns)]
            ref other => Err(unsupported(&format!(
                "{other:?} (codec disabled at build time)"
            ))),
        }
    };
}

/// Decoder over an owned stream that can move to another thread.
#[allow(unused_mut, unused_variables)]
pub(crate) fn open_decompressor<R: Read + Send + 'static>(
    comp_mode: CompressionMode,
    mut reader: R,
    uncompressed_len: u64,
) -> std::io::Result<Box<dyn Read + Send>> {
    decoder_chain!(comp_mode, reader, uncompressed_len)
}

/// Decoder over a borrowed stream, for callers that parse a section in place and
/// then need the underlying reader back.
#[allow(unused_mut, unused_variables)]
pub(crate) fn open_decompressor_local<'a, R: Read + 'a>(
    comp_mode: CompressionMode,
    mut reader: R,
    uncompressed_len: u64,
) -> std::io::Result<Box<dyn Read + 'a>> {
    decoder_chain!(comp_mode, reader, uncompressed_len)
}
