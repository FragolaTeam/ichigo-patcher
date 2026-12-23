//! Layer 4. Public `KrDiff` (feature `krdiff`): `info`, `try_apply` and, with `krdiff-create`, `try_create`.
//! Thin: the format work lives in `utils/patch/krdir.rs` and `utils/create/krdir.rs`. The legacy `bool`
//! methods exist for compatibility and are the only code that prints (to stderr).

use crate::patchers::{KrDiff, PatchOptions};
#[cfg(feature = "krdiff-create")]
use crate::utils::create::krdir::{KrCreateOptions, create};
use crate::utils::diff_info::{DiffFormat, DiffInfo, compression_name};
use crate::utils::patch::krdir::KrPatchDir;
use crate::utils::patch::krdir::{parse_hd13, parse_hd19};
use std::fs::create_dir_all;
use std::path::PathBuf;

/*
WARNING: This shit is extremely cursed and is modification of standard HDiff format, it is not something you should use it can break and go to fuckshit anytime...
This only exists to support TwintailLauncher's use case and is very hacked to hell compared to actual standard HDiff patching part
HERE BE DRAGONS you are warned!!!
#FuckKuroGames btw
*/

impl KrDiff {
    /// Initialize the `HDIFF` kuro modified patcher.
    pub fn new(
        source_path: impl Into<PathBuf>,
        diff_path: impl Into<PathBuf>,
        dest_path: impl Into<PathBuf>,
    ) -> Self {
        KrDiff {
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

    /// Get information about initialized `HDIFF` kuro modified file.
    pub fn info(&self) -> crate::Result<DiffInfo> {
        let mut file = std::fs::File::open(&self.diff_path)?;
        let hd19 = parse_hd19(&mut file)?;
        let hd13 = parse_hd13(&mut file)?;

        Ok(DiffInfo {
            format: DiffFormat::KrDiff,
            is_directory: true,
            compression: compression_name(&hd19.comp_mode),
            checksum: hd19.checksum_type.clone(),
            old_size: hd19.old_ref_size,
            new_size: hd19.new_ref_size,
            cover_count: hd13.covers.len() as u64,
            window_count: None,
            old_file_count: Some(hd19.head.old_files.len() as u64),
            new_file_count: Some(hd19.head.new_files.len() as u64),
        })
    }

    /// Builds a KrDiff from `source_path` (old tree) to `dest_path` (new tree),
    /// writing it to `diff_path`. This is Kuro's format, not vanilla hdiffz.
    #[cfg(feature = "krdiff-create")]
    pub fn try_create(&self) -> crate::Result<()> {
        create(
            &self.source_path.to_string_lossy(),
            &self.dest_path.to_string_lossy(),
            &self.diff_path.to_string_lossy(),
            &KrCreateOptions::default(),
        )?;
        Ok(())
    }

    /// Like [`KrDiff::try_create`] but reports success as a `bool` (errors go to stderr).
    #[cfg(feature = "krdiff-create")]
    pub fn create(&mut self) -> bool {
        match self.try_create() {
            Ok(()) => true,
            Err(e) => {
                eprintln!("[KrDiff::create] Error: {e}");
                false
            }
        }
    }

    /// Apply the patch, returning `true` on success (errors go to stderr).
    /// Prefer [`KrDiff::try_apply`].
    pub fn apply(&mut self) -> bool {
        match self.try_apply() {
            Ok(()) => true,
            Err(e) => {
                eprintln!("[KrDiff::apply] Error: {e}");
                false
            }
        }
    }

    /// Apply the patch. Every path in the diff is confined to the source / destination directory.
    pub fn try_apply(&self) -> crate::Result<()> {
        let src = &self.source_path;
        let diffp = &self.diff_path;
        let dst = &self.dest_path;
        if !src.is_dir() {
            return Err(crate::Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("[KrDiff] source {} is not a directory", src.display()),
            )));
        }
        if !diffp.is_file() {
            return Err(crate::Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("[KrDiff] diff file {} does not exist", diffp.display()),
            )));
        }
        if !dst.exists() {
            create_dir_all(dst)?;
        }

        let patcher =
            KrPatchDir::new(diffp.to_string_lossy().into_owned()).with_options(self.options);
        patcher.patch(&src.to_string_lossy(), &dst.to_string_lossy())?;
        Ok(())
    }
}
