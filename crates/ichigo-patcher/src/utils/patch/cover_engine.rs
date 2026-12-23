//! Layer 2. The HDIFF13 cover/RLE engine (`PatchCoreImpl`) shared by single-file h13 and directory patches:
//! enumerates cover headers, copies old clips, applies RLE-coded differences into the output.
//! Large (550 lines) and format-critical: change only with the vectors in `tests/formats.rs` and `dir_diff.rs`.

use crate::safety::safe_join;
use crate::utils::binary::{BinaryExtensions, read_long_7bit_from_slice};
use crate::utils::types::{
    CoverHeader, DirectoryReferencePair, HeaderInfo, PatchCore, PatchCoreImpl, RleRefClip,
    SeekableRead,
};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};

const K_SIGN_TAG_BIT: u8 = 1;
const K_BYTE_RLE_TYPE: u8 = 2;
/// RLE control codes (top `K_BYTE_RLE_TYPE` bits of the control byte). 0 and 1 add the constant
/// `0u8.wrapping_sub(code)` (0x00 = skip, 0xFF = subtract one) to a run of old bytes.
const RLE_COPY: u8 = 3; // add the next bytes of the RLE code stream
const RLE_SET_BYTE: u8 = 2; // add one explicit byte read from the RLE code stream
const MAX_MEM_BUFFER_LEN: i64 = 7 << 20; // 7 MiB: switch to in-memory cover parsing below this
const MAX_MEM_BUFFER_LIMIT: usize = 10 << 20; // 10 MiB: flush cache output above this
const MAX_ARRAY_POOL_LEN: usize = 4 << 20; // 4 MiB: shared read buffer
const MAX_ARRAY_POOL_SECOND_OFFSET: usize = MAX_ARRAY_POOL_LEN / 2;

impl PatchCore for PatchCoreImpl {
    fn set_directory_reference_pair(&mut self, pair: DirectoryReferencePair) {
        self.dir_reference_pair = Some(pair);
    }

    fn uncover_buffer_clips_stream(
        &mut self,
        clips: &mut [Box<dyn Read + Send>],
        input_stream: &mut dyn SeekableRead,
        output_stream: &mut dyn Write,
        header_info: &HeaderInfo,
    ) -> std::io::Result<()> {
        self.write_cover_stream_to_output(
            clips,
            input_stream,
            output_stream,
            header_info.chunk_info.cover_count,
            header_info.chunk_info.cover_buf_size,
            header_info.new_data_size,
            header_info.old_data_size,
        )
    }
}

impl PatchCoreImpl {
    pub fn new(input_path: std::path::PathBuf, output_path: std::path::PathBuf) -> Self {
        Self {
            path_input: input_path,
            path_output: output_path,
            dir_reference_pair: None,
        }
    }

    pub fn enumerate_cover_headers(
        mut cover_reader: &mut dyn Read,
        cover_size: i64,
        cover_count: i64,
    ) -> std::io::Result<Vec<CoverHeader>> {
        if cover_size < 0 || cover_count < 0 {
            return Err(bad("negative cover size or count"));
        }
        let mut headers = Vec::with_capacity(crate::safety::prealloc(cover_count as u64));
        let mut last_old_pos_back = 0i64;
        let mut last_new_pos_back = 0i64;
        let mut remaining = cover_count;

        if cover_size < MAX_MEM_BUFFER_LEN {
            let mut buffer = vec![0u8; cover_size as usize]; // < 7 MiB by the branch above
            cover_reader.read_exact(&mut buffer)?;

            let mut offset = 0usize;
            while remaining > 0 {
                remaining -= 1;

                let old_pos_back = last_old_pos_back;
                let new_pos_back = last_new_pos_back;
                let p_sign = *buffer
                    .get(offset)
                    .ok_or_else(|| bad("cover buffer ended early"))?;
                offset += 1;

                let inc_old_pos_sign = p_sign >> (8 - K_SIGN_TAG_BIT);
                let inc_old_pos =
                    read_long_7bit_from_slice(&buffer, &mut offset, K_SIGN_TAG_BIT, p_sign)?;
                let old_pos = if inc_old_pos_sign == 0 {
                    old_pos_back.checked_add(inc_old_pos)
                } else {
                    old_pos_back.checked_sub(inc_old_pos)
                }
                .ok_or_else(|| bad("cover position overflow"))?;

                let copy_length = read_long_7bit_from_slice(&buffer, &mut offset, 0, 0)?;
                let cover_length = read_long_7bit_from_slice(&buffer, &mut offset, 0, 0)?;
                let new_pos_back = new_pos_back
                    .checked_add(copy_length)
                    .ok_or_else(|| bad("cover position overflow"))?;
                last_old_pos_back = old_pos
                    .checked_add(cover_length)
                    .ok_or_else(|| bad("cover position overflow"))?;
                last_new_pos_back = new_pos_back
                    .checked_add(cover_length)
                    .ok_or_else(|| bad("cover position overflow"))?;
                headers.push(CoverHeader::new(
                    old_pos,
                    new_pos_back,
                    cover_length,
                    remaining,
                ));
            }
        } else {
            while remaining > 0 {
                remaining -= 1;

                let old_pos_back = last_old_pos_back;
                let new_pos_back = last_new_pos_back;
                let mut p_sign_buf = [0u8; 1];
                cover_reader.read_exact(&mut p_sign_buf)?;
                let p_sign = p_sign_buf[0];

                let inc_old_pos_sign = p_sign >> (8 - K_SIGN_TAG_BIT);
                let inc_old_pos = cover_reader.read_long_7bit_tagged(K_SIGN_TAG_BIT, p_sign)?;
                let old_pos = if inc_old_pos_sign == 0 {
                    old_pos_back.checked_add(inc_old_pos)
                } else {
                    old_pos_back.checked_sub(inc_old_pos)
                }
                .ok_or_else(|| bad("cover position overflow"))?;

                let copy_length = cover_reader.read_long_7bit()?;
                let cover_length = cover_reader.read_long_7bit()?;
                let new_pos_back = new_pos_back
                    .checked_add(copy_length)
                    .ok_or_else(|| bad("cover position overflow"))?;
                last_old_pos_back = old_pos
                    .checked_add(cover_length)
                    .ok_or_else(|| bad("cover position overflow"))?;
                last_new_pos_back = new_pos_back
                    .checked_add(cover_length)
                    .ok_or_else(|| bad("cover position overflow"))?;
                headers.push(CoverHeader::new(
                    old_pos,
                    new_pos_back,
                    cover_length,
                    remaining,
                ));
            }
        }
        Ok(headers)
    }

    #[allow(clippy::too_many_arguments)]
    fn write_cover_stream_to_output(
        &mut self,
        clips: &mut [Box<dyn Read + Send>],
        input_stream: &mut dyn SeekableRead,
        output_stream: &mut dyn Write,
        cover_count: i64,
        cover_size: i64,
        new_data_size: i64,
        old_data_size: i64,
    ) -> std::io::Result<()> {
        let mut shared_buffer = vec![0u8; MAX_ARRAY_POOL_LEN];
        let mut cache = Cursor::new(Vec::<u8>::new());

        self.run_copy_similar_files_routine()?;
        let mut new_pos_back = 0i64;
        let mut rle_struct = RleRefClip::default();
        let (left, right) = clips.split_at_mut(2);
        let headers = Self::enumerate_cover_headers(&mut *left[0], cover_size, cover_count)?;

        for cover in &headers {
            // Reject impossible geometry up front instead of panicking or looping on it later.
            if cover.cover_length < 0
                || cover.old_pos < 0
                || cover.new_pos < new_pos_back
                || cover
                    .old_pos
                    .checked_add(cover.cover_length)
                    .is_none_or(|e| e > old_data_size)
                || cover
                    .new_pos
                    .checked_add(cover.cover_length)
                    .is_none_or(|e| e > new_data_size)
            {
                return Err(bad("cover lies outside the old or new data"));
            }
            if new_pos_back < cover.new_pos {
                let copy_length = cover.new_pos - new_pos_back;
                Self::tbytes_copy_stream_from_old_clip(
                    &mut cache,
                    &mut *right[1],
                    copy_length,
                    &mut shared_buffer,
                )?;
                Self::tbytes_determine_rle_type(
                    &mut rle_struct,
                    &mut cache,
                    copy_length,
                    &mut shared_buffer,
                    &mut *left[1],
                    &mut *right[0],
                )?;
            }

            Self::tbytes_copy_old_clip_patch(
                &mut cache,
                input_stream,
                &mut rle_struct,
                cover.old_pos,
                cover.cover_length,
                &mut shared_buffer,
                &mut *left[1],
                &mut *right[0],
            )?;
            new_pos_back = cover.new_pos + cover.cover_length;
            if cache.get_ref().len() > MAX_MEM_BUFFER_LIMIT || cover.is_last() {
                Self::write_cache_to_output(&mut cache, output_stream)?;
            }
        }

        if new_pos_back < new_data_size {
            let copy_length = new_data_size - new_pos_back;
            Self::tbytes_copy_stream_from_old_clip(
                &mut cache,
                &mut *right[1],
                copy_length,
                &mut shared_buffer,
            )?;
            Self::tbytes_determine_rle_type(
                &mut rle_struct,
                &mut cache,
                copy_length,
                &mut shared_buffer,
                &mut *left[1],
                &mut *right[0],
            )?;
            Self::write_cache_to_output(&mut cache, output_stream)?;
        }
        Ok(())
    }

    fn write_cache_to_output(
        cache: &mut Cursor<Vec<u8>>,
        output: &mut dyn Write,
    ) -> std::io::Result<()> {
        output.write_all(cache.get_ref())?;
        cache.get_mut().clear();
        cache.set_position(0);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn tbytes_copy_old_clip_patch(
        out_cache: &mut Cursor<Vec<u8>>,
        input_stream: &mut dyn SeekableRead,
        rle_loader: &mut RleRefClip,
        old_pos: i64,
        add_length: i64,
        shared_buffer: &mut [u8],
        rle_ctrl_stream: &mut dyn Read,
        rle_code_stream: &mut dyn Read,
    ) -> std::io::Result<()> {
        let last_pos = out_cache.position();
        input_stream.seek(SeekFrom::Start(old_pos as u64))?;
        Self::tbytes_copy_stream_inner(
            input_stream,
            out_cache,
            shared_buffer,
            add_length as usize,
        )?;
        out_cache.seek(SeekFrom::Start(last_pos))?;
        Self::tbytes_determine_rle_type(
            rle_loader,
            out_cache,
            add_length,
            shared_buffer,
            rle_ctrl_stream,
            rle_code_stream,
        )
    }

    pub(crate) fn tbytes_copy_stream_from_old_clip(
        out_cache: &mut Cursor<Vec<u8>>,
        copy_reader: &mut dyn Read,
        copy_length: i64,
        shared_buffer: &mut [u8],
    ) -> std::io::Result<()> {
        let last_pos = out_cache.position();
        Self::tbytes_copy_stream_inner(
            copy_reader,
            out_cache,
            shared_buffer,
            copy_length as usize,
        )?;
        out_cache.seek(SeekFrom::Start(last_pos))?;
        Ok(())
    }

    pub(crate) fn tbytes_copy_stream_inner(
        input: &mut dyn Read,
        output: &mut Cursor<Vec<u8>>,
        shared_buffer: &mut [u8],
        mut read_len: usize,
    ) -> std::io::Result<()> {
        while read_len > 0 {
            let to_read = shared_buffer.len().min(read_len);
            input.read_exact(&mut shared_buffer[..to_read])?;
            output.write_all(&shared_buffer[..to_read])?;
            read_len -= to_read;
        }
        Ok(())
    }

    fn tbytes_determine_rle_type(
        rle_loader: &mut RleRefClip,
        out_cache: &mut Cursor<Vec<u8>>,
        mut copy_length: i64,
        shared_buffer: &mut [u8],
        mut rle_ctrl_stream: &mut dyn Read,
        rle_code_stream: &mut dyn Read,
    ) -> std::io::Result<()> {
        Self::tbytes_set_rle(
            rle_loader,
            out_cache,
            &mut copy_length,
            shared_buffer,
            rle_code_stream,
        )?;

        while copy_length > 0 {
            let mut p_sign_buf = [0u8; 1];
            rle_ctrl_stream.read_exact(&mut p_sign_buf)?;
            let p_sign = p_sign_buf[0];

            let rle_type = p_sign >> (8 - K_BYTE_RLE_TYPE);
            let mut length = rle_ctrl_stream.read_long_7bit_tagged(K_BYTE_RLE_TYPE, p_sign)?;
            length = length
                .checked_add(1)
                .filter(|l| *l > 0)
                .ok_or_else(|| bad("invalid RLE length"))?;

            if rle_type == RLE_COPY {
                rle_loader.mem_copy_length = length;
                Self::tbytes_set_rle(
                    rle_loader,
                    out_cache,
                    &mut copy_length,
                    shared_buffer,
                    rle_code_stream,
                )?;
                continue;
            }

            rle_loader.mem_set_length = length;
            if rle_type == RLE_SET_BYTE {
                let mut val = [0u8; 1];
                rle_code_stream.read_exact(&mut val)?;
                rle_loader.mem_set_value = val[0];
                Self::tbytes_set_rle(
                    rle_loader,
                    out_cache,
                    &mut copy_length,
                    shared_buffer,
                    rle_code_stream,
                )?;
                continue;
            }
            rle_loader.mem_set_value = (0u8).wrapping_sub(rle_type);
            Self::tbytes_set_rle(
                rle_loader,
                out_cache,
                &mut copy_length,
                shared_buffer,
                rle_code_stream,
            )?;
        }
        Ok(())
    }

    fn tbytes_set_rle(
        rle_loader: &mut RleRefClip,
        out_cache: &mut Cursor<Vec<u8>>,
        copy_length: &mut i64,
        shared_buffer: &mut [u8],
        rle_code_stream: &mut dyn Read,
    ) -> std::io::Result<()> {
        Self::tbytes_set_rle_single(rle_loader, out_cache, copy_length, shared_buffer)?;

        // Work in chunks that fit the shared buffer's two halves, so a long RLE run can never overrun it.
        while rle_loader.mem_copy_length > 0 && *copy_length > 0 {
            let decode_step = rle_loader
                .mem_copy_length
                .min(*copy_length)
                .min(MAX_ARRAY_POOL_SECOND_OFFSET as i64) as usize;
            let last_pos = out_cache.position();
            rle_code_stream.read_exact(&mut shared_buffer[..decode_step])?;
            out_cache.read_exact(
                &mut shared_buffer
                    [MAX_ARRAY_POOL_SECOND_OFFSET..MAX_ARRAY_POOL_SECOND_OFFSET + decode_step],
            )?;
            out_cache.seek(SeekFrom::Start(last_pos))?;
            Self::tbytes_set_rle_vector_software(
                rle_loader,
                out_cache,
                copy_length,
                decode_step,
                shared_buffer,
                0,
                MAX_ARRAY_POOL_SECOND_OFFSET,
            )?;
        }
        Ok(())
    }

    pub(crate) fn tbytes_set_rle_single(
        rle_loader: &mut RleRefClip,
        out_cache: &mut Cursor<Vec<u8>>,
        copy_length: &mut i64,
        shared_buffer: &mut [u8],
    ) -> std::io::Result<()> {
        if rle_loader.mem_set_length == 0 {
            return Ok(());
        }
        let mem_set_step = rle_loader.mem_set_length.min(*copy_length);
        if mem_set_step < 0 {
            return Err(bad("negative RLE run"));
        }

        if rle_loader.mem_set_value != 0 {
            let mut left = mem_set_step as usize;
            while left > 0 {
                let len = left.min(shared_buffer.len());
                let last_pos = out_cache.position();
                out_cache.read_exact(&mut shared_buffer[..len])?;
                out_cache.seek(SeekFrom::Start(last_pos))?;
                for b in &mut shared_buffer[..len] {
                    *b = b.wrapping_add(rle_loader.mem_set_value);
                }
                out_cache.write_all(&shared_buffer[..len])?;
                left -= len;
            }
        } else {
            let cur = out_cache.position();
            out_cache.set_position(cur + mem_set_step as u64);
        }
        *copy_length -= mem_set_step;
        rle_loader.mem_set_length -= mem_set_step;
        Ok(())
    }

    fn tbytes_set_rle_vector_software(
        rle_loader: &mut RleRefClip,
        out_cache: &mut Cursor<Vec<u8>>,
        copy_length: &mut i64,
        decode_step: usize,
        buf: &mut [u8],
        rle_idx: usize,
        old_idx: usize,
    ) -> std::io::Result<()> {
        for i in 0..decode_step {
            buf[rle_idx + i] = buf[rle_idx + i].wrapping_add(buf[old_idx + i]);
        }
        out_cache.write_all(&buf[rle_idx..rle_idx + decode_step])?;
        rle_loader.mem_copy_length -= decode_step as i64;
        *copy_length -= decode_step as i64;
        Ok(())
    }

    pub fn is_path_a_dir(input: &str) -> bool {
        input.is_empty() || input.ends_with('/')
    }

    fn run_copy_similar_files_routine(&mut self) -> std::io::Result<()> {
        if let Some(pair) = self.dir_reference_pair.take() {
            let r = self.copy_old_similar_to_new_files(&pair);
            self.dir_reference_pair = Some(pair);
            r?;
        }
        Ok(())
    }

    pub(crate) fn prepare_dir_outputs(
        &self,
        dir_data: &DirectoryReferencePair,
    ) -> std::io::Result<()> {
        self.copy_old_similar_to_new_files(dir_data)
    }

    fn copy_old_similar_to_new_files(
        &self,
        dir_data: &DirectoryReferencePair,
    ) -> std::io::Result<()> {
        for pair in &dir_data.data_same_pair_list {
            let new_path = &dir_data.new_utf8_path_list[pair.new_index as usize];
            if Self::is_path_a_dir(new_path) {
                continue;
            }
            let old_full = safe_join(
                &self.path_input,
                &dir_data.old_utf8_path_list[pair.old_index as usize],
            )?;
            let new_full = safe_join(&self.path_output, new_path)?;
            if let Some(parent) = new_full.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&old_full, &new_full)?;
        }

        let new_ref_count = dir_data.new_ref_list.len();
        let same_pair_count = dir_data.data_same_pair_list.len();
        let path_count = dir_data.new_utf8_path_list.len();

        let mut cur_new_ref_index = 0usize;
        let mut cur_path_index = 0usize;
        let mut cur_same_pair_index = 0usize;

        while cur_path_index < path_count {
            let is_new_ref = cur_new_ref_index < new_ref_count
                && cur_path_index == dir_data.new_ref_list[cur_new_ref_index] as usize;
            let is_same_pair = cur_same_pair_index < same_pair_count
                && cur_path_index
                    == dir_data.data_same_pair_list[cur_same_pair_index].new_index as usize;

            if is_new_ref {
                let path =
                    &dir_data.new_utf8_path_list[dir_data.new_ref_list[cur_new_ref_index] as usize];
                if Self::is_path_a_dir(path) {
                    cur_path_index += 1;
                }
                cur_new_ref_index += 1;
            } else if is_same_pair {
                cur_same_pair_index += 1;
                cur_path_index += 1;
            } else {
                let path = &dir_data.new_utf8_path_list[cur_path_index];
                let combined = safe_join(&self.path_output, path)?;
                if !path.is_empty() {
                    if Self::is_path_a_dir(path) {
                        std::fs::create_dir_all(&combined)?;
                    } else if !combined.exists() {
                        std::fs::File::create(&combined)?;
                    }
                }
                cur_path_index += 1;
            }
        }
        Ok(())
    }
}

fn bad(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, format!("[cover] {msg}"))
}
