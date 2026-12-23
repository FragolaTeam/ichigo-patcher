//! Format-specific patchers.

use std::path::PathBuf;

pub mod hdiff;
#[cfg(feature = "krdiff")]
pub mod krdiff;

pub use crate::utils::diff_info::{DiffFormat, DiffInfo};
pub use crate::utils::mt::PatchOptions;

/// Kuro's modified directory diff (`.krdiff` / `.krpdiff`).
#[cfg(feature = "krdiff")]
pub struct KrDiff {
    source_path: PathBuf,
    diff_path: PathBuf,
    dest_path: PathBuf,
    pub(crate) options: PatchOptions,
}

/// Standard HDiffPatch diffs: single files (`HDIFF13`, `HDIFFSF20`, `HDIFFW26`) and directories (`HDIFF19`).
pub struct HDiff {
    source_path: PathBuf,
    diff_path: PathBuf,
    dest_path: PathBuf,
    pub(crate) options: PatchOptions,
}
