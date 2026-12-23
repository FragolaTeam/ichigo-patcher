//! Layer 5. `Patcher`: picks HDiff or KrDiff for a diff file and forwards `info`/`apply`.
//! KrDiff and HDIFF19 share one header, so the only signal is the `.krdiff`/`.krpdiff` extension plus a
//! successful KrDiff parse (D8 in docs/DECISIONS.md). Without that extension nothing changes: HDiff.

use std::path::{Path, PathBuf};

use crate::error::Result;
#[cfg(feature = "krdiff")]
use crate::patchers::KrDiff;
use crate::patchers::{DiffFormat, DiffInfo, HDiff, PatchOptions};

enum Inner {
    HDiff(HDiff),
    #[cfg(feature = "krdiff")]
    KrDiff(KrDiff),
}

/// Extensions Kuro uses for KrDiff files (compared case-insensitively).
const KRDIFF_EXTENSIONS: [&str; 2] = ["krdiff", "krpdiff"];

fn has_krdiff_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| KRDIFF_EXTENSIONS.iter().any(|k| e.eq_ignore_ascii_case(k)))
}

/// Format-agnostic entry point: sniffs the diff header and dispatches to the right patcher.
pub struct Patcher {
    inner: Inner,
    diff: PathBuf,
}

impl Patcher {
    /// Detects the format of `diff` without touching any other file.
    ///
    /// KrDiff and a standard `HDIFF19` directory diff have the same header, so the header alone
    /// cannot tell them apart. Files named `*.krdiff` / `*.krpdiff` (Kuro's extensions) are tried as
    /// KrDiff first, and are KrDiff only if they parse as one; everything else is detected from
    /// its header as before. Without the `krdiff` feature such a file is reported as
    /// [`DiffFormat::KrDiff`] and [`Patcher::open`] refuses it with `Error::Unsupported`.
    pub fn detect(diff: impl AsRef<Path>) -> Result<DiffFormat> {
        let diff = diff.as_ref();
        if has_krdiff_extension(diff) {
            #[cfg(feature = "krdiff")]
            if let Ok(info) = KrDiff::new(PathBuf::new(), diff, PathBuf::new()).info() {
                return Ok(info.format);
            }
            #[cfg(not(feature = "krdiff"))]
            {
                std::fs::File::open(diff)?;
                return Ok(DiffFormat::KrDiff);
            }
        }
        match HDiff::new(PathBuf::new(), diff, PathBuf::new()).info() {
            Ok(info) => Ok(info.format),
            Err(hdiff_err) => {
                #[cfg(feature = "krdiff")]
                if let Ok(info) = KrDiff::new(PathBuf::new(), diff, PathBuf::new()).info() {
                    return Ok(info.format);
                }
                Err(hdiff_err)
            }
        }
    }

    /// Opens a patch job: `source` + `diff` -> `dest` (files, or directories for directory diffs).
    pub fn open(
        source: impl Into<PathBuf>,
        diff: impl Into<PathBuf>,
        dest: impl Into<PathBuf>,
    ) -> Result<Self> {
        let (source, diff, dest) = (source.into(), diff.into(), dest.into());
        let format = Self::detect(&diff)?;
        let inner = match format {
            #[cfg(feature = "krdiff")]
            DiffFormat::KrDiff => Inner::KrDiff(KrDiff::new(source, diff.clone(), dest)),
            #[cfg(not(feature = "krdiff"))]
            DiffFormat::KrDiff => {
                return Err(crate::Error::Unsupported(
                    "KrDiff support is disabled in this build".into(),
                ));
            }
            _ => Inner::HDiff(HDiff::new(source, diff.clone(), dest)),
        };
        Ok(Patcher { inner, diff })
    }

    /// Overrides threading and the pipeline memory budget.
    pub fn with_options(mut self, options: PatchOptions) -> Self {
        self.inner = match self.inner {
            Inner::HDiff(p) => Inner::HDiff(p.with_options(options)),
            #[cfg(feature = "krdiff")]
            Inner::KrDiff(p) => Inner::KrDiff(p.with_options(options)),
        };
        self
    }

    /// Path of the diff this patcher was opened with.
    pub fn diff_path(&self) -> &Path {
        &self.diff
    }

    pub fn info(&self) -> Result<DiffInfo> {
        match &self.inner {
            Inner::HDiff(p) => p.info(),
            #[cfg(feature = "krdiff")]
            Inner::KrDiff(p) => p.info(),
        }
    }

    pub fn apply(&self) -> Result<()> {
        match &self.inner {
            Inner::HDiff(p) => p.try_apply(),
            #[cfg(feature = "krdiff")]
            Inner::KrDiff(p) => p.try_apply(),
        }
    }
}
