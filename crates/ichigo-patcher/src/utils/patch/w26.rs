//! Layer 3. `HDIFFW26` windowed patcher: windows of old data are loaded (optionally prefetched by a
//! thread), covers applied, the new data written and digested. `MetaRing` is the window-metadata refill
//! schedule and is pinned against the original arithmetic by tests; the overlap arithmetic (`compute_window_overlap`,
//! `load_window_old`) decides which old bytes are re-read. Do not change either without `tests/window_geometry.rs`.

use std::io::{Read, Seek, SeekFrom, Write};

use crate::utils::checksum::Checksum;
use crate::utils::compression::{IO_BUF_SIZE, open_decompressor};
use crate::utils::mt::{PatchOptions, ThreadedReader, WindowPrefetcher};
use crate::utils::patch::step_engine::{
    MemOld, patch_step_loop, read_packed_uint, read_sign_pos_by_last_pos,
};
use crate::utils::types::{ChecksumMode, CompressionMode, SeekableRead, WindowDiffInfo};
use crate::utils::window_info::{MAX_WINDOW_META_COUNT, bad};

#[derive(Clone, Copy, Default)]
struct WinInfo {
    old_pos: u64,
    len: u64,
}

/// A refill of the metadata ring: `len` entries to be stored from slot `write_idx` on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Refill {
    write_idx: usize,
    len: usize,
}

/// Per-window metadata (old-file slice of each window), kept in a ring of `window_meta_count`
/// slots. The diff stores it in batches: a full ring before window 0, then half a ring every
/// `window_meta_count / 2` windows, so the next batch is always read before it is needed and never
/// overwrites a slot that a pending window still needs.
///
/// This type only knows the schedule and owns the storage; reading the batch from the diff stays in
/// `PatchW::read_meta_batch`. `window_meta_count` must be a power of two in `2..=MAX_WINDOW_META_COUNT`
/// (checked when the head is parsed).
struct MetaRing {
    slots: [WinInfo; MAX_WINDOW_META_COUNT as usize],
    meta_count: u64,
    window_count: u64,
    /// Number of windows whose metadata has been loaded so far.
    loaded_end: u64,
    /// Old-window positions are delta-coded across the whole diff, so this persists across batches.
    last_old_pos: u64,
}

impl MetaRing {
    fn new(meta_count: u64, window_count: u64) -> Self {
        Self {
            slots: [WinInfo::default(); MAX_WINDOW_META_COUNT as usize],
            meta_count,
            window_count,
            loaded_end: 0,
            last_old_pos: 0,
        }
    }

    /// The batch that must be read before window `wi` starts, if any.
    fn due(&self, wi: u64) -> Option<Refill> {
        if (wi & ((self.meta_count >> 1) - 1)) != 0 || self.loaded_end >= self.window_count {
            return None;
        }
        let saved = if wi == 0 {
            self.meta_count
        } else {
            self.meta_count >> 1
        };
        let write_idx = (self.loaded_end & (self.meta_count - 1)) as usize;
        let len = (self.window_count - self.loaded_end).min(saved) as usize;
        Some(Refill { write_idx, len })
    }

    /// Records that the batch returned by `due` has been stored.
    fn commit(&mut self, refill: Refill) {
        self.loaded_end += refill.len as u64;
    }

    fn get(&self, wi: u64) -> WinInfo {
        self.slots[(wi & (self.meta_count - 1)) as usize]
    }
}

fn compute_window_overlap(
    prev_pos: u64,
    prev_end: u64,
    curr_pos: u64,
    curr_end: u64,
) -> (u64, u64, u64) {
    let o_start = prev_pos.max(curr_pos);
    let o_end = prev_end.min(curr_end);
    if o_start >= o_end {
        (0, 0, 0)
    } else if curr_pos >= prev_pos && curr_end <= prev_end {
        (curr_end - curr_pos, curr_pos - prev_pos, 0)
    } else if curr_pos >= prev_pos && curr_pos < prev_end {
        (prev_end - curr_pos, curr_pos - prev_pos, 0)
    } else if curr_end > prev_pos && curr_end <= prev_end {
        (curr_end - prev_pos, 0, prev_pos - curr_pos)
    } else {
        (prev_end - prev_pos, 0, prev_pos - curr_pos)
    }
}

pub(crate) struct PatchW {
    info: WindowDiffInfo,
    checksum_mode: ChecksumMode,
    options: PatchOptions,
}

impl PatchW {
    pub(crate) fn new(info: WindowDiffInfo) -> Self {
        let checksum_mode: ChecksumMode = info.checksum_type.parse().unwrap_or_default();
        Self {
            info,
            checksum_mode,
            options: PatchOptions::default(),
        }
    }

    pub(crate) fn with_options(mut self, options: PatchOptions) -> Self {
        self.options = options;
        self
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn patch(
        &self,
        diff_file: std::fs::File,
        diff_info_pos: u64,
        old: &mut dyn SeekableRead,
        old_size: u64,
        out: &mut dyn Write,
        comp_override: Option<CompressionMode>,
        old_path: Option<&std::path::Path>,
    ) -> std::io::Result<()> {
        let info = &self.info;
        if old_size != info.old_data_size {
            return Err(bad(format!(
                "[HDIFFW26] old data size mismatch: header says {}, input is {}",
                info.old_data_size, old_size
            )));
        }

        let comp_mode: CompressionMode = if info.compress_type.is_empty() {
            comp_override.unwrap_or(CompressionMode::Nocomp)
        } else {
            info.compress_type
                .parse()
                .unwrap_or(CompressionMode::Nocomp)
        };

        // Body layout: [extraData][window metadata + step data], optionally compressed as one stream.
        let body_pos = diff_info_pos + info.window_data_pos;
        let on_disk_len = if info.compressed_size > 0 {
            info.compressed_size
        } else {
            info.uncompressed_size
        };

        let mut file = diff_file;
        file.seek(SeekFrom::Start(body_pos))?;
        let bounded = std::io::BufReader::with_capacity(IO_BUF_SIZE, file.take(on_disk_len));
        let raw: Box<dyn Read + Send> = if info.compressed_size > 0 {
            open_decompressor(comp_mode, bounded, info.uncompressed_size)?
        } else {
            Box::new(bounded)
        };
        // Overlaps decompression with the old-data reads and output writes.
        let pipeline = self.options.pipeline(IO_BUF_SIZE);
        let mut diff: Box<dyn Read> = if pipeline.is_threaded() {
            Box::new(ThreadedReader::new(raw, pipeline))
        } else {
            raw
        };

        // Buffers are sized from the validated header and reused for the whole patch.
        let mut old_buf = crate::safety::zeroed(info.max_window_old_size, "HDIFFW26 old window")?;
        let mut step_buf = crate::safety::zeroed(info.max_step_mem_size, "HDIFFW26 step buffer")?;
        let mut io_buf = vec![0u8; IO_BUF_SIZE];

        // Skip extraData, which precedes the window stream.
        let mut skipped = 0u64;
        while skipped < info.extra_data_size {
            let take = (io_buf.len() as u64).min(info.extra_data_size - skipped) as usize;
            diff.read_exact(&mut io_buf[..take])?;
            skipped += take as u64;
        }

        let mut checksum_new =
            if self.checksum_mode.checksum_byte_size() == Some(info.checksum_byte_size as usize) {
                self.checksum_mode.new_checksum()
            } else {
                None
            };
        let mut prefetch = match old_path {
            Some(path) if self.options.threads > 1 => WindowPrefetcher::new(
                path,
                info.max_window_old_size as usize,
                self.options.memory_budget,
                (info.window_meta_count as usize) + 2,
                old_size,
            ),
            _ => None,
        };

        let written = self.run_windows(
            &mut diff,
            old,
            out,
            &mut old_buf,
            &mut step_buf,
            &mut io_buf,
            &mut checksum_new,
            &mut prefetch,
        )?;
        if written != info.new_data_size {
            return Err(bad(format!(
                "[HDIFFW26] produced {} bytes but header declares {}",
                written, info.new_data_size
            )));
        }

        if let Some(cs) = checksum_new {
            let got = cs.finish();
            if got != info.stored_checksum_new() {
                return Err(crate::Error::ChecksumMismatch(
                    "[HDIFFW26] new data does not match its stored digest".into(),
                )
                .into());
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn run_windows(
        &self,
        diff: &mut dyn Read,
        old: &mut dyn SeekableRead,
        out: &mut dyn Write,
        old_buf: &mut [u8],
        step_buf: &mut [u8],
        io_buf: &mut [u8],
        checksum_new: &mut Option<Checksum>,
        prefetch: &mut Option<WindowPrefetcher>,
    ) -> std::io::Result<u64> {
        let info = &self.info;
        let mut ring = MetaRing::new(info.window_meta_count, info.window_count);
        // Extent of the slice currently sitting in `old_buf`, for overlap reuse.
        let mut last_old_pos = 0u64;
        let mut last_old_end = 0u64;
        let mut written = 0u64;

        for wi in 0..info.window_count {
            if let Some(refill) = ring.due(wi) {
                self.read_meta_batch(
                    diff,
                    &mut ring.last_old_pos,
                    &mut ring.slots,
                    refill.write_idx,
                    refill.len,
                )?;
                if let Some(p) = prefetch.as_ref() {
                    for w in &ring.slots[refill.write_idx..refill.write_idx + refill.len] {
                        p.submit(w.old_pos, w.len as usize);
                    }
                }
                ring.commit(refill);
            }

            let sub_cover_count = read_packed_uint(diff)?;
            if sub_cover_count > info.max_sub_cover_count {
                return Err(bad(
                    "[HDIFFW26] window sub-cover count exceeds maxSubCoverCount",
                ));
            }

            let WinInfo {
                old_pos: window_old_pos,
                len,
            } = ring.get(wi);
            let window_old_len = len as usize;

            // Cover state is per-window: the reference re-initialises it on
            // every `_patch_single_stream_loop` call, so positions are relative
            // to this window's old slice and to its slice of the new data.
            match prefetch.as_mut() {
                Some(p) => {
                    let buf = p.next()?;
                    run_window(
                        diff,
                        out,
                        &buf[..window_old_len],
                        sub_cover_count,
                        step_buf,
                        io_buf,
                        &mut written,
                        checksum_new,
                    )?;
                    p.recycle(buf);
                }
                None => {
                    self.load_window_old(
                        old,
                        old_buf,
                        window_old_pos,
                        window_old_len as u64,
                        &mut last_old_pos,
                        &mut last_old_end,
                    )?;
                    run_window(
                        diff,
                        out,
                        &old_buf[..window_old_len],
                        sub_cover_count,
                        step_buf,
                        io_buf,
                        &mut written,
                        checksum_new,
                    )?;
                }
            }
        }
        Ok(written)
    }

    fn read_meta_batch(
        &self,
        diff: &mut dyn Read,
        last_old_pos: &mut u64,
        win_infos: &mut [WinInfo],
        write_idx: usize,
        batch: usize,
    ) -> std::io::Result<()> {
        let info = &self.info;
        // The metadata block is packed varints; read it into a scratch buffer so
        // the slice-based unpacker can run over it.
        let mut scratch = Vec::with_capacity(batch * 24);
        for i in 0..batch {
            let len = read_packed_uint(diff)?;
            scratch.clear();
            read_signed_pos(diff, &mut scratch, last_old_pos)?;

            if len > info.max_window_old_size {
                return Err(bad("[HDIFFW26] window old length exceeds maxWindowOldSize"));
            }
            if *last_old_pos > info.old_data_size || len > info.old_data_size - *last_old_pos {
                return Err(bad(
                    "[HDIFFW26] window old range falls outside the old file",
                ));
            }
            win_infos[write_idx + i] = WinInfo {
                old_pos: *last_old_pos,
                len,
            };
            *last_old_pos += len;
        }
        Ok(())
    }

    fn load_window_old(
        &self,
        old: &mut dyn SeekableRead,
        old_buf: &mut [u8],
        window_old_pos: u64,
        window_old_len: u64,
        last_old_pos: &mut u64,
        last_old_end: &mut u64,
    ) -> std::io::Result<()> {
        let window_old_end = window_old_pos + window_old_len;
        let (reuse_len, reuse_off, no_overlap_left) =
            compute_window_overlap(*last_old_pos, *last_old_end, window_old_pos, window_old_end);

        if reuse_len > 0 {
            old_buf.copy_within(
                reuse_off as usize..(reuse_off + reuse_len) as usize,
                no_overlap_left as usize,
            );
        }
        if no_overlap_left > 0 {
            old.seek(SeekFrom::Start(window_old_pos))?;
            old.read_exact(&mut old_buf[..no_overlap_left as usize])?;
        }
        if no_overlap_left + reuse_len < window_old_len {
            let from = no_overlap_left + reuse_len;
            old.seek(SeekFrom::Start(window_old_pos + from))?;
            old.read_exact(&mut old_buf[from as usize..window_old_len as usize])?;
        }

        *last_old_pos = window_old_pos;
        *last_old_end = window_old_end;
        Ok(())
    }
}

fn read_signed_pos(
    diff: &mut dyn Read,
    scratch: &mut Vec<u8>,
    last_pos: &mut u64,
) -> std::io::Result<()> {
    // The value is self-delimiting: read bytes until the continuation bit clears.
    let mut b = [0u8; 1];
    diff.read_exact(&mut b)?;
    scratch.push(b[0]);
    // Tag bit 1 means the continuation flag is bit 6 on the first byte.
    if (b[0] & 0x40) != 0 {
        loop {
            diff.read_exact(&mut b)?;
            scratch.push(b[0]);
            if (b[0] & 0x80) == 0 {
                break;
            }
        }
    }
    let mut p: &[u8] = scratch;
    read_sign_pos_by_last_pos(&mut p, last_pos)
}

#[allow(clippy::too_many_arguments)]
fn run_window(
    diff: &mut dyn Read,
    out: &mut dyn Write,
    window: &[u8],
    sub_cover_count: u64,
    step_buf: &mut [u8],
    io_buf: &mut [u8],
    written: &mut u64,
    checksum_new: &mut Option<Checksum>,
) -> std::io::Result<()> {
    let mut mem_old = MemOld { data: window };
    match checksum_new.as_mut() {
        Some(cs) => {
            let mut tee = ChecksumWriter {
                inner: out,
                checksum: cs,
            };
            patch_step_loop(
                diff,
                &mut tee,
                &mut mem_old,
                sub_cover_count,
                step_buf,
                io_buf,
                written,
            )
        }
        None => patch_step_loop(
            diff,
            out,
            &mut mem_old,
            sub_cover_count,
            step_buf,
            io_buf,
            written,
        ),
    }
}

struct ChecksumWriter<'a, 'b> {
    inner: &'a mut dyn Write,
    checksum: &'b mut Checksum,
}

impl<'a, 'b> Write for ChecksumWriter<'a, 'b> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write_all(buf)?;
        self.checksum.append(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(window, write_idx, len)` for every refill, driving the ring the way `run_windows` does.
    fn schedule(window_count: u64, meta_count: u64) -> Vec<(u64, usize, usize)> {
        let mut ring = MetaRing::new(meta_count, window_count);
        let mut out = Vec::new();
        for wi in 0..window_count {
            if let Some(r) = ring.due(wi) {
                out.push((wi, r.write_idx, r.len));
                ring.commit(r);
            }
        }
        out
    }

    #[test]
    fn schedule_matches_the_reference_implementation() {
        // Expected values come from the pre-MetaRing inline logic (full ring first, then half-ring
        // refills every meta_count/2 windows).
        assert_eq!(schedule(0, 2), vec![]);
        assert_eq!(schedule(1, 2), vec![(0, 0, 1)]);
        assert_eq!(
            schedule(5, 2),
            vec![(0, 0, 2), (1, 0, 1), (2, 1, 1), (3, 0, 1)]
        );
        assert_eq!(schedule(5, 4), vec![(0, 0, 4), (2, 0, 1)]);
        assert_eq!(
            schedule(10, 4),
            vec![(0, 0, 4), (2, 0, 2), (4, 2, 2), (6, 0, 2)]
        );
        assert_eq!(schedule(7, 8), vec![(0, 0, 7)]);
        assert_eq!(
            schedule(20, 8),
            vec![(0, 0, 8), (4, 0, 4), (8, 4, 4), (12, 0, 4)]
        );
        assert_eq!(schedule(3, 64), vec![(0, 0, 3)]);
    }

    /// Every window's metadata is loaded before it is used, no pending window's slot is overwritten,
    /// batches never run past the end of the ring, and exactly `window_count` entries are loaded.
    #[test]
    fn ring_never_loses_or_clobbers_metadata() {
        let mut meta_count = 2u64;
        while meta_count <= MAX_WINDOW_META_COUNT {
            for window_count in 0..=300u64 {
                let mut ring = MetaRing::new(meta_count, window_count);
                for wi in 0..window_count {
                    if let Some(r) = ring.due(wi) {
                        assert!(
                            r.len > 0 && r.write_idx + r.len <= meta_count as usize,
                            "batch leaves the ring: {r:?}"
                        );
                        for k in 0..r.len {
                            let window = ring.loaded_end + k as u64;
                            if window >= meta_count {
                                assert!(
                                    window - meta_count < wi,
                                    "window {window} overwrites the slot of unused window {}",
                                    window - meta_count
                                );
                            }
                            ring.slots[r.write_idx + k] = WinInfo {
                                old_pos: window,
                                len: 0,
                            };
                        }
                        ring.commit(r);
                    }
                    assert!(
                        ring.loaded_end > wi,
                        "window {wi} used before its metadata was loaded (meta_count {meta_count})"
                    );
                    assert_eq!(
                        ring.get(wi).old_pos,
                        wi,
                        "slot of window {wi} holds another window (meta_count {meta_count})"
                    );
                }
                assert_eq!(ring.loaded_end, window_count);
            }
            meta_count <<= 1;
        }
    }
}
