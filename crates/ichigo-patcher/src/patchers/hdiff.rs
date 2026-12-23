//! Layer 4. Public `HDiff`: reads the header, refuses what this build cannot verify or decode *before*
//! creating any output, then dispatches to h13 / sf20 / w26 (single file) or `PatchDir` (directory).
//! Single-file output goes to `<dest>.ichigo-tmp` (`TempOutput`: created exclusively, flushed, renamed over
//! `dest`, deleted on any other exit). Directory patches write in place. See docs/CONTRACTS.md §3.

use crate::Error;
use crate::patchers::{HDiff, PatchOptions};
use crate::utils::compression::IO_BUF_SIZE;
use crate::utils::diff_info::{DiffFormat, DiffInfo, checksum_name, compression_name};
use crate::utils::header::Header;
use crate::utils::mt::ThreadedWriter;
use crate::utils::patch::dir::PatchDir;
use crate::utils::patch::h13::PatchSingle;
use crate::utils::patch::sf20::PatchSF;
use crate::utils::patch::w26::PatchW;
use crate::utils::types::{DataReferenceInfo, HeaderInfo, PayloadKind};
use std::ffi::OsString;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

impl HDiff {
    /// Initialize the `HDIFF` patcher.
    pub fn new(
        source_path: impl Into<PathBuf>,
        diff_path: impl Into<PathBuf>,
        dest_path: impl Into<PathBuf>,
    ) -> Self {
        HDiff {
            source_path: source_path.into(),
            diff_path: diff_path.into(),
            dest_path: dest_path.into(),
            options: PatchOptions::default(),
        }
    }

    /// Overrides the default threading and pipeline memory budget.
    pub fn with_options(mut self, options: PatchOptions) -> Self {
        self.options = options;
        self
    }

    /// Get information about initialized `HDIFF` file.
    pub fn info(&self) -> crate::Result<DiffInfo> {
        let mut file = File::open(&self.diff_path)?;
        let mut header: HeaderInfo = Default::default();
        let mut reference: DataReferenceInfo = Default::default();
        let is_dir = Header::try_parse_header_info(
            &mut file,
            &self.diff_path.to_string_lossy(),
            &mut header,
            &mut reference,
        )?;
        let is_directory = header.is_directory_patch(is_dir);

        let (format, window_count) = match header.payload_kind() {
            PayloadKind::W26 => (
                DiffFormat::HDiffW26,
                header.window_diff_info.as_ref().map(|w| w.window_count),
            ),
            PayloadKind::Sf20 => (DiffFormat::HDiffSf20, None),
            PayloadKind::Hdiff13 => (DiffFormat::HDiff13, None),
        };

        Ok(DiffInfo {
            format,
            is_directory,
            compression: compression_name(&header.comp_mode),
            checksum: checksum_name(&header.checksum_mode),
            old_size: header.old_data_size.max(0) as u64,
            new_size: header.new_data_size.max(0) as u64,
            cover_count: header.chunk_info.cover_count.max(0) as u64,
            window_count,
            old_file_count: if is_directory {
                Some(reference.input_ref_file_count as u64)
            } else {
                None
            },
            new_file_count: if is_directory {
                Some(reference.output_ref_file_count as u64)
            } else {
                None
            },
        })
    }

    /// Apply the patch, returning `true` on success (errors are printed to stderr).
    /// Prefer [`HDiff::try_apply`], which returns the typed error.
    pub fn apply(&mut self) -> bool {
        match self.try_apply() {
            Ok(()) => true,
            Err(e) => {
                eprintln!("[HDiff::apply] Error: {e}");
                false
            }
        }
    }

    /// Apply the patch.
    ///
    /// Single-file output is written to `<dest>.ichigo-tmp` and renamed over `dest` only after the
    /// whole patch (and any digest check) succeeded, so a failed or interrupted run never leaves a
    /// half-written `dest`, and `source == dest` is safe. Directory patches write in place.
    pub fn try_apply(&self) -> crate::Result<()> {
        let mut diff_file = File::open(&self.diff_path)?;
        let mut header_info: HeaderInfo = Default::default();
        let mut reference_info: DataReferenceInfo = Default::default();
        let is_dir_patch = Header::try_parse_header_info(
            &mut diff_file,
            &self.diff_path.to_string_lossy(),
            &mut header_info,
            &mut reference_info,
        )?;

        if !self.options.allow_unverified && !header_info.checksum_mode.is_available() {
            return Err(Error::Unsupported(format!(
                "diff uses checksum {:?}, which this build cannot verify (see PatchOptions::with_allow_unverified)",
                header_info.checksum_mode
            )));
        }

        // Same idea for the codec: refuse before any output file exists, not halfway through.
        if header_info.uses_compression(&reference_info) && !header_info.comp_mode.is_available() {
            return Err(Error::Unsupported(format!(
                "diff is compressed with {}, which this build cannot decode (enable the matching codec feature)",
                compression_name(&header_info.comp_mode)
            )));
        }

        if header_info.is_directory_patch(is_dir_patch) {
            let mut patcher = PatchDir::new(
                header_info,
                reference_info,
                self.diff_path.to_string_lossy().into_owned(),
            );
            patcher.set_options(self.options);
            patcher.patch(
                &self.source_path.to_string_lossy(),
                &self.dest_path.to_string_lossy(),
            )?;
            return Ok(());
        }

        let mut old_file = File::open(&self.source_path)?;
        let old_len = old_file.metadata()?.len();
        if i64::try_from(old_len).ok() != Some(header_info.old_data_size) {
            return Err(Error::SizeMismatch(format!(
                "input file is {} bytes, diff expects {}",
                old_len, header_info.old_data_size
            )));
        }

        let (tmp, out_file) = TempOutput::create(tmp_path(&self.dest_path))?;
        self.write_single(&header_info, &mut old_file, old_len as i64, out_file)?;
        tmp.commit(&self.dest_path, self.options.fsync)?;
        Ok(())
    }

    fn write_single(
        &self,
        header_info: &HeaderInfo,
        old_file: &mut File,
        old_len: i64,
        out_file: File,
    ) -> crate::Result<()> {
        // Same open file description as the writer's: `sync_all` on it flushes what the writer wrote.
        let durable = if self.options.fsync {
            Some(out_file.try_clone()?)
        } else {
            None
        };
        let pipeline = self.options.pipeline(IO_BUF_SIZE);

        if pipeline.is_threaded() {
            let mut out = ThreadedWriter::new(Box::new(out_file), pipeline);
            self.run(header_info, old_file, old_len, &mut out)?;
            out.finish()?;
        } else {
            let mut out = BufWriter::with_capacity(IO_BUF_SIZE, out_file);
            self.run(header_info, old_file, old_len, &mut out)?;
            out.flush()?;
        }
        // Data must be on disk before the rename publishes it; an error here is a real I/O error.
        if let Some(f) = durable {
            f.sync_all()?;
        }
        Ok(())
    }

    fn run(
        &self,
        header_info: &HeaderInfo,
        old_file: &mut File,
        old_len: i64,
        out: &mut dyn Write,
    ) -> crate::Result<()> {
        match header_info.payload_kind() {
            PayloadKind::W26 => {
                let info = header_info.window_diff_info.clone().ok_or_else(|| {
                    Error::InvalidPatch("HDIFFW26 header without window info".into())
                })?;
                let diff_file = File::open(&self.diff_path)?;
                PatchW::new(info).with_options(self.options).patch(
                    diff_file,
                    0,
                    old_file,
                    old_len as u64,
                    out,
                    Some(header_info.comp_mode.clone()),
                    Some(self.source_path.as_path()),
                )?;
            }
            PayloadKind::Sf20 => PatchSF::new(header_info.clone())
                .with_options(self.options)
                .patch(old_file, out, &self.diff_path.to_string_lossy())?,
            PayloadKind::Hdiff13 => PatchSingle::new(header_info.clone())
                .with_options(self.options)
                .patch(old_file, out, &self.diff_path.to_string_lossy())?,
        }
        Ok(())
    }
}

#[cfg(unix)]
fn sync_parent_dir(path: &Path) {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

/// Windows cannot open a directory as a file; `MoveFileEx` already writes through.
#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) {}

/// Owns the `<dest>.ichigo-tmp` file: unless `commit` renames it into place it is deleted on drop,
/// whichever way the patch ends (error, failed rename, unwinding panic).
struct TempOutput {
    path: PathBuf,
    armed: bool,
}

impl TempOutput {
    /// Creates the temporary file exclusively. If it already exists, either another patch is
    /// writing to the same destination or a previous run was killed; in both cases the file is not
    /// ours to touch, so the guard is only armed after creation succeeds and the existing file is
    /// left alone.
    fn create(path: PathBuf) -> std::io::Result<(Self, File)> {
        let file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "{} already exists: another patch is writing to this destination, or a previous run was interrupted (delete it if no other patch is running)",
                        path.display()
                    ),
                ));
            }
            Err(e) => return Err(e),
        };
        Ok((Self { path, armed: true }, file))
    }

    /// Renames the temporary file over `dest`; with `sync_dir`, then flushes the directory entry so
    /// the rename itself survives a power cut. The flush is best effort: not every filesystem
    /// supports it and the data is already safe, so its failure is not an apply failure.
    fn commit(mut self, dest: &Path, sync_dir: bool) -> std::io::Result<()> {
        std::fs::rename(&self.path, dest)?;
        self.armed = false;
        if sync_dir {
            sync_parent_dir(dest);
        }
        Ok(())
    }
}

impl Drop for TempOutput {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn tmp_path(dest: &Path) -> PathBuf {
    let mut name: OsString = dest.as_os_str().to_owned();
    name.push(".ichigo-tmp");
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ichigo-hdiff-{}-{name}", std::process::id()))
    }

    #[test]
    fn temp_output_is_removed_unless_committed() {
        let tmp = scratch("dropped.ichigo-tmp");
        let (guard, _file) = TempOutput::create(tmp.clone()).unwrap();
        assert!(tmp.exists());
        drop(guard);
        assert!(!tmp.exists());
    }

    /// An existing temporary file is never ours to delete or overwrite: the second writer fails
    /// with `AlreadyExists` and the first one's file survives untouched.
    #[test]
    fn existing_temp_file_is_refused_and_left_alone() {
        let tmp = scratch("busy.ichigo-tmp");
        std::fs::write(&tmp, b"someone else's").unwrap();
        let e = TempOutput::create(tmp.clone()).err().expect("must refuse");
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(e.to_string().contains("ichigo-tmp"), "{e}");
        assert_eq!(std::fs::read(&tmp).unwrap(), b"someone else's");
        let _ = std::fs::remove_file(tmp);
    }

    #[test]
    fn temp_output_commit_moves_it_into_place() {
        let (tmp, dest) = (scratch("ok.ichigo-tmp"), scratch("ok"));
        let (guard, mut f) = TempOutput::create(tmp.clone()).unwrap();
        std::io::Write::write_all(&mut f, b"done").unwrap();
        guard.commit(&dest, true).unwrap();
        assert!(!tmp.exists());
        assert_eq!(std::fs::read(&dest).unwrap(), b"done");
        let _ = std::fs::remove_file(dest);
    }

    /// A rename that fails must not leave the temp file behind (it used to).
    #[test]
    fn failed_commit_cleans_up() {
        let tmp = scratch("bad.ichigo-tmp");
        let dest = scratch("bad-dir");
        let (guard, _f) = TempOutput::create(tmp.clone()).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        assert!(guard.commit(&dest, true).is_err());
        assert!(!tmp.exists());
        let _ = std::fs::remove_dir(dest);
    }
}
