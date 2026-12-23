//! Layer 1. All concurrency in the crate, and nothing else spawns threads: `ThreadedReader`/`ThreadedWriter`
//! (decode-ahead and write-behind), `WindowPrefetcher` (W26 old-data read-ahead), `PipelineConfig` and the public
//! `PatchOptions`. Every worker is joined in `Drop`; no error path may leave a worker waiting for a buffer.
//! The lifecycle table is in docs/CONTRACTS.md ("Hilos, ciclo de vida y concurrencia"). Measure before tuning.

use std::io::{Read, Write};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::JoinHandle;

#[derive(Debug, Clone, Copy)]
pub struct PipelineConfig {
    pub threads: usize,
    pub buf_size: usize,
    pub depth: usize,
}

impl PipelineConfig {
    pub fn from_budget(threads: usize, budget: usize, buf_size: usize) -> Self {
        let threads = threads.max(1);
        if threads == 1 {
            return Self {
                threads: 1,
                buf_size,
                depth: 0,
            };
        }
        // Input and output pipelines share the budget, and each needs at least
        // two buffers to overlap at all. Shrink the buffer before giving up, and
        // fall back to single-threaded rather than exceeding the budget.
        const MIN_BUF: usize = 32 * 1024;
        let per_stage = budget / 2;
        let mut buf_size = buf_size.max(1);
        while buf_size > MIN_BUF && per_stage / buf_size < 2 {
            buf_size /= 2;
        }
        let depth = per_stage / buf_size;
        if depth < 2 {
            return Self {
                threads: 1,
                buf_size,
                depth: 0,
            };
        }
        Self {
            threads,
            buf_size,
            depth: depth.min(8),
        }
    }

    pub fn is_threaded(&self) -> bool {
        self.threads > 1 && self.depth > 0
    }
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self::from_budget(default_threads(), 64 << 20, 256 * 1024)
    }
}

pub fn default_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

fn read_fill(r: &mut dyn Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

pub struct ThreadedReader {
    data: Receiver<std::io::Result<Vec<u8>>>,
    free: SyncSender<Vec<u8>>,
    cur: Vec<u8>,
    pos: usize,
    eof: bool,
    /// Once the producer reported an error, every later read repeats it: a failed stream must
    /// never look like a clean end of file to a caller that reads again.
    failed: Option<(std::io::ErrorKind, String)>,
    handle: Option<JoinHandle<()>>,
}

impl ThreadedReader {
    pub fn new(mut inner: Box<dyn Read + Send>, cfg: PipelineConfig) -> Self {
        let (data_tx, data) = sync_channel::<std::io::Result<Vec<u8>>>(cfg.depth);
        let (free, free_rx) = sync_channel::<Vec<u8>>(cfg.depth + 1);
        for _ in 0..cfg.depth {
            let _ = free.send(vec![0u8; cfg.buf_size]);
        }
        let buf_size = cfg.buf_size;
        let handle = std::thread::spawn(move || {
            while let Ok(mut buf) = free_rx.recv() {
                if buf.len() < buf_size {
                    buf.resize(buf_size, 0);
                }
                match read_fill(&mut *inner, &mut buf) {
                    Ok(0) => {
                        let _ = data_tx.send(Ok(Vec::new()));
                        break;
                    }
                    Ok(n) => {
                        buf.truncate(n);
                        if data_tx.send(Ok(buf)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = data_tx.send(Err(e));
                        break;
                    }
                }
            }
        });
        Self {
            data,
            free,
            cur: Vec::new(),
            pos: 0,
            eof: false,
            failed: None,
            handle: Some(handle),
        }
    }
}

impl Read for ThreadedReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if let Some((kind, msg)) = &self.failed {
            return Err(std::io::Error::new(*kind, msg.clone()));
        }
        if self.pos == self.cur.len() {
            if self.eof {
                return Ok(0);
            }
            let done = std::mem::take(&mut self.cur);
            // `cur` is empty now, so the cursor must be too: otherwise a read after EOF computes
            // `cur.len() - pos` on an emptied buffer and underflows.
            self.pos = 0;
            if !done.is_empty() {
                let _ = self.free.try_send(done);
            }
            match self.data.recv() {
                Ok(Ok(buf)) => {
                    if buf.is_empty() {
                        self.eof = true;
                        return Ok(0);
                    }
                    self.cur = buf;
                    self.pos = 0;
                }
                Ok(Err(e)) => {
                    self.eof = true;
                    self.failed = Some((e.kind(), e.to_string()));
                    return Err(e);
                }
                Err(_) => {
                    // The producer always sends an end marker before it stops on purpose, so a
                    // closed channel without one means it died (panic in a decoder). Reporting a
                    // clean end of file here would hand the caller a silently truncated stream.
                    self.eof = true;
                    let kind = std::io::ErrorKind::UnexpectedEof;
                    let msg = "diff reader thread stopped unexpectedly";
                    self.failed = Some((kind, msg.to_string()));
                    return Err(std::io::Error::new(kind, msg));
                }
            }
        }
        let n = (self.cur.len() - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Drop for ThreadedReader {
    fn drop(&mut self) {
        // Dropping the free sender lets the producer observe a closed channel.
        let (dead, _) = sync_channel(1);
        let _ = std::mem::replace(&mut self.free, dead);
        while self.data.recv().is_ok() {}
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub struct ThreadedWriter {
    data: Option<SyncSender<Vec<u8>>>,
    free: Receiver<Vec<u8>>,
    cur: Vec<u8>,
    buf_size: usize,
    handle: Option<JoinHandle<std::io::Result<()>>>,
    failed: bool,
}

impl ThreadedWriter {
    pub fn new(mut inner: Box<dyn Write + Send>, cfg: PipelineConfig) -> Self {
        let (data, data_rx) = sync_channel::<Vec<u8>>(cfg.depth);
        let (free_tx, free) = sync_channel::<Vec<u8>>(cfg.depth + 1);
        let handle = std::thread::spawn(move || -> std::io::Result<()> {
            while let Ok(buf) = data_rx.recv() {
                inner.write_all(&buf)?;
                // try_send: a full free pool means the consumer is allocating
                // its own buffers, so dropping this one is correct. A blocking
                // send here deadlocks against the bounded data channel.
                let _ = free_tx.try_send(buf);
            }
            inner.flush()
        });
        Self {
            data: Some(data),
            free,
            cur: Vec::with_capacity(cfg.buf_size),
            buf_size: cfg.buf_size,
            handle: Some(handle),
            failed: false,
        }
    }

    fn take_buffer(&mut self) -> Vec<u8> {
        match self.free.try_recv() {
            Ok(mut b) => {
                b.clear();
                b
            }
            Err(_) => Vec::with_capacity(self.buf_size),
        }
    }

    fn push(&mut self) -> std::io::Result<()> {
        if self.cur.is_empty() {
            return Ok(());
        }
        let next = self.take_buffer();
        let full = std::mem::replace(&mut self.cur, next);
        // `data` is only taken by `finish`/`Drop`; if it is gone the worker is gone too.
        match self.data.as_ref().map(|tx| tx.send(full)) {
            Some(Ok(())) => Ok(()),
            Some(Err(_)) | None => Err(self.worker_failure()),
        }
    }

    /// The worker hung up, so it already returned: it hit an I/O error (disk full, ...) or
    /// panicked. Joining is immediate and recovers that real error instead of a generic
    /// "broken pipe". Later calls (handle already taken) fall back to the generic one.
    fn worker_failure(&mut self) -> std::io::Error {
        self.failed = true;
        match self.handle.take() {
            Some(h) => match h.join() {
                Ok(Err(e)) => e,
                Ok(Ok(())) => {
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "writer thread stopped")
                }
                Err(_) => std::io::Error::other("writer thread panicked"),
            },
            None => std::io::Error::new(std::io::ErrorKind::BrokenPipe, "writer thread stopped"),
        }
    }

    pub fn finish(mut self) -> std::io::Result<()> {
        self.push()?;
        drop(self.data.take());
        match self.handle.take() {
            Some(h) => h
                .join()
                .map_err(|_| std::io::Error::other("writer thread panicked"))?,
            None => Ok(()),
        }
    }
}

impl Write for ThreadedWriter {
    fn write(&mut self, mut data: &[u8]) -> std::io::Result<usize> {
        let total = data.len();
        while !data.is_empty() {
            let space = self.buf_size.saturating_sub(self.cur.len()).max(1);
            let n = space.min(data.len());
            self.cur.extend_from_slice(&data[..n]);
            data = &data[n..];
            if self.cur.len() >= self.buf_size {
                self.push()?;
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.push()
    }
}

impl Drop for ThreadedWriter {
    fn drop(&mut self) {
        drop(self.data.take());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// How a patch is applied.
///
/// `#[non_exhaustive]`: build it with `default()`/`auto()`/`single_threaded()` and the `with_*`
/// builders, so new options can be added without breaking callers.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct PatchOptions {
    pub threads: usize,
    pub memory_budget: usize,
    /// Apply even if the diff names a digest this build cannot compute. Off by default:
    /// an integrity check that cannot run is an error, not a silent skip.
    pub allow_unverified: bool,
    /// Single-file output only: flush the finished file to stable storage before it replaces the
    /// destination, then flush the directory entry (Unix). On by default; a power cut can then leave
    /// the old file or the new one, never an empty destination. Costs one disk flush per patch.
    pub fsync: bool,
}

impl Default for PatchOptions {
    /// Single-threaded by default, because the benefit is workload-dependent
    /// while the memory cost is not.
    ///
    /// With `threads > 1` the diff stream is read ahead on one thread, output is
    /// written on another, and HDIFFW26 prefetches upcoming old-data windows
    /// (`WindowPrefetcher`). Measured:
    ///
    /// * 3 GiB, 1539 windows, page-cache resident: 2.7 s -> 2.3 s (~15% faster),
    ///   6.1 MiB -> 14.5 MiB.
    /// * 10 GiB, I/O-bound: no gain (18.6 s vs 19.6 s), 12.6 MiB -> 38.9 MiB.
    /// * 1 GiB decompression-bound lzma: no gain (8.2 s vs 8.4 s). A diff is one
    ///   sequential compressed stream, so the decode itself cannot be split.
    ///
    /// Opt in with `with_threads(n)` when a profile shows it helps; raise or
    /// lower `with_memory_budget` to control how many windows stay in flight.
    fn default() -> Self {
        Self {
            threads: 1,
            memory_budget: 64 << 20,
            allow_unverified: false,
            fsync: true,
        }
    }
}

impl PatchOptions {
    pub fn single_threaded() -> Self {
        Self {
            threads: 1,
            memory_budget: 8 << 20,
            allow_unverified: false,
            fsync: true,
        }
    }

    /// One worker per available core (capped at 8) with a 64 MiB pipeline budget.
    pub fn auto() -> Self {
        let n = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(8);
        Self::default().with_threads(n)
    }

    /// Skip the check that refuses diffs whose digest type is unavailable in this build.
    pub fn with_allow_unverified(mut self, allow: bool) -> Self {
        self.allow_unverified = allow;
        self
    }

    /// Turn the durability flush (see [`PatchOptions::fsync`]) on or off.
    pub fn with_fsync(mut self, fsync: bool) -> Self {
        self.fsync = fsync;
        self
    }

    pub fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads.max(1);
        self
    }

    pub fn with_memory_budget(mut self, bytes: usize) -> Self {
        self.memory_budget = bytes;
        self
    }

    pub fn pipeline(&self, buf_size: usize) -> PipelineConfig {
        PipelineConfig::from_budget(self.threads, self.memory_budget, buf_size)
    }
}

/// Reads upcoming HDIFFW26 old-data windows on a background thread.
///
/// Mirrors `hcache_window_old_mt`: the main loop submits a batch of window
/// extents as soon as it has parsed the metadata, then collects them in order.
/// Peak memory is `depth * max_window_size`, and the request queue is sized to
/// hold a whole metadata batch so submitting can never block the consumer that
/// recycles the buffers.
///
/// Lifecycle: one worker thread and one extra file handle, both owned by this value. `Drop`
/// always stops and joins the worker, even when windows were submitted and never collected
/// (an error ended the patch early).
pub struct WindowPrefetcher {
    req: Option<SyncSender<(u64, usize)>>,
    done: Receiver<std::io::Result<Vec<u8>>>,
    free: SyncSender<Vec<u8>>,
    handle: Option<JoinHandle<()>>,
}

impl WindowPrefetcher {
    /// Returns `None` when the budget cannot fund at least two windows in
    /// flight, in which case the caller keeps the serial read path.
    pub fn new(
        path: &std::path::Path,
        max_window_size: usize,
        budget: usize,
        req_capacity: usize,
        expected_len: u64,
    ) -> Option<Self> {
        if max_window_size == 0 {
            return None;
        }
        let depth = (budget / max_window_size).min(4);
        if depth < 2 {
            return None;
        }
        let mut file = std::fs::File::open(path).ok()?;
        // The source is reopened by path, so it could be a different file than the one the caller
        // validated. Only a file of the validated size is read ahead; otherwise the caller keeps
        // reading through its own handle.
        if file.metadata().ok()?.len() != expected_len {
            return None;
        }

        let (req_tx, req_rx) = sync_channel::<(u64, usize)>(req_capacity.max(2));
        let (done_tx, done) = sync_channel::<std::io::Result<Vec<u8>>>(depth);
        let (free, free_rx) = sync_channel::<Vec<u8>>(depth + 1);
        for _ in 0..depth {
            let _ = free.send(vec![0u8; max_window_size]);
        }

        let handle = std::thread::spawn(move || {
            use std::io::{Read, Seek, SeekFrom};
            while let Ok((pos, len)) = req_rx.recv() {
                let mut buf = match free_rx.recv() {
                    Ok(b) => b,
                    Err(_) => break,
                };
                if buf.len() < len {
                    buf.resize(len, 0);
                }
                let result = file
                    .seek(SeekFrom::Start(pos))
                    .and_then(|_| file.read_exact(&mut buf[..len]))
                    .map(|_| buf);
                let failed = result.is_err();
                if done_tx.send(result).is_err() || failed {
                    break;
                }
            }
        });

        Some(Self {
            req: Some(req_tx),
            done,
            free,
            handle: Some(handle),
        })
    }

    pub fn submit(&self, pos: u64, len: usize) {
        if let Some(req) = self.req.as_ref() {
            let _ = req.send((pos, len));
        }
    }

    pub fn next(&mut self) -> std::io::Result<Vec<u8>> {
        match self.done.recv() {
            Ok(r) => r,
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "old-window prefetch thread stopped",
            )),
        }
    }

    pub fn recycle(&self, buf: Vec<u8>) {
        let _ = self.free.try_send(buf);
    }
}

impl Drop for WindowPrefetcher {
    fn drop(&mut self) {
        drop(self.req.take());
        // The worker may be parked waiting for a buffer that will never be recycled (windows were
        // submitted but not collected). Closing the buffer channel wakes it, so the drain below ends.
        let (dead, _) = sync_channel(1);
        let _ = std::mem::replace(&mut self.free, dead);
        while self.done.recv().is_ok() {}
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    struct Shared(Arc<Mutex<Vec<u8>>>);
    impl Write for Shared {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct FullDisk {
        left: usize,
    }
    impl Write for FullDisk {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if self.left < b.len() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "no space left on device",
                ));
            }
            self.left -= b.len();
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Yields `good` bytes, then fails with a non-EOF error forever.
    struct Flaky {
        good: usize,
    }
    impl Read for Flaky {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            if self.good == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "boom",
                ));
            }
            let n = self.good.min(b.len());
            b[..n].fill(1);
            self.good -= n;
            Ok(n)
        }
    }

    #[test]
    fn threaded_reader_error_is_sticky_not_eof() {
        let cfg = PipelineConfig::from_budget(4, 1 << 20, 1024);
        let mut r = ThreadedReader::new(Box::new(Flaky { good: 3000 }), cfg);
        let mut buf = [0u8; 512];
        let mut first_err = None;
        for _ in 0..64 {
            match r.read(&mut buf) {
                Ok(0) => panic!("clean EOF reported before the error"),
                Ok(_) => {}
                Err(e) => {
                    first_err = Some(e);
                    break;
                }
            }
        }
        let e = first_err.expect("the producer error must surface");
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
        for _ in 0..3 {
            let again = r
                .read(&mut buf)
                .expect_err("a failed reader must keep failing, never return Ok(0)");
            assert_eq!(again.kind(), std::io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn threaded_reader_clean_eof_still_ends_cleanly() {
        let cfg = PipelineConfig::from_budget(4, 1 << 20, 1024);
        let data = vec![9u8; 5000];
        let mut r = ThreadedReader::new(Box::new(std::io::Cursor::new(data.clone())), cfg);
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert_eq!(got, data);
        assert_eq!(r.read(&mut [0u8; 8]).unwrap(), 0);
    }

    #[test]
    fn threaded_writer_preserves_bytes() {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let cfg = PipelineConfig::from_budget(4, 1 << 20, 4096);
        let mut w = ThreadedWriter::new(Box::new(Shared(sink.clone())), cfg);
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        w.write_all(&data).unwrap();
        w.finish().unwrap();
        assert_eq!(*sink.lock().unwrap(), data);
    }

    #[test]
    fn threaded_writer_reports_the_real_io_error() {
        let cfg = PipelineConfig::from_budget(4, 1 << 20, 4096);
        let mut w = ThreadedWriter::new(Box::new(FullDisk { left: 10_000 }), cfg);
        let chunk = vec![7u8; 4096];
        let mut err = None;
        for _ in 0..10_000 {
            if let Err(e) = w.write_all(&chunk) {
                err = Some(e);
                break;
            }
        }
        match err {
            Some(e) => {
                assert_eq!(e.kind(), std::io::ErrorKind::StorageFull, "got {e}");
                // Later calls stay errors (never panic, never silently succeed).
                assert!(w.write_all(&chunk).is_err() || w.flush().is_err());
            }
            None => {
                let e = w.finish().expect_err("disk is full");
                assert_eq!(e.kind(), std::io::ErrorKind::StorageFull, "got {e}");
            }
        }
    }

    /// Runs `f` on a helper thread and fails (instead of hanging the suite) if it does not return.
    fn must_finish(what: &str, f: impl FnOnce() + Send + 'static) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            f();
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok(),
            "{what}: did not finish (deadlock)"
        );
    }

    fn scratch_file(name: &str, len: usize) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("ichigo-mt-{}-{name}", std::process::id()));
        std::fs::write(&p, vec![1u8; len]).unwrap();
        p
    }

    /// Dropping the prefetcher after an early error (checksum mismatch, full disk, ...) leaves
    /// submitted-but-uncollected windows behind; the worker must not wait for buffers nobody
    /// will recycle.
    #[test]
    fn window_prefetcher_drop_with_pending_requests_does_not_hang() {
        let path = scratch_file("drop-pending", 4096);
        let p2 = path.clone();
        must_finish("prefetcher drop", move || {
            let pf = WindowPrefetcher::new(&p2, 16, 64, 64, 4096).expect("depth 4");
            for i in 0..20 {
                pf.submit(i * 16, 16);
            }
            drop(pf);
        });
        let _ = std::fs::remove_file(path);
    }

    /// The prefetcher reopens the source by path; if that file is not the one that was validated
    /// (replaced or resized meanwhile) the caller must fall back to the validated handle.
    #[test]
    fn window_prefetcher_refuses_a_source_of_unexpected_size() {
        let path = scratch_file("size", 100);
        assert!(WindowPrefetcher::new(&path, 16, 64, 8, 100).is_some());
        assert!(WindowPrefetcher::new(&path, 16, 64, 8, 101).is_none());
        let _ = std::fs::remove_file(path);
    }

    struct Panics;
    impl Read for Panics {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("decoder bug")
        }
    }

    /// A producer that dies without sending its end marker is a failure, not a clean end of file:
    /// a truncated stream must never look complete.
    #[test]
    fn threaded_reader_producer_panic_is_an_error_not_eof() {
        must_finish("reader panic", || {
            let cfg = PipelineConfig::from_budget(4, 1 << 20, 4096);
            let mut r = ThreadedReader::new(Box::new(Panics), cfg);
            let mut buf = [0u8; 16];
            let e = r.read(&mut buf).expect_err("producer panicked");
            assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof, "got {e}");
            assert!(r.read(&mut buf).is_err(), "failure must be sticky");
        });
    }
}
