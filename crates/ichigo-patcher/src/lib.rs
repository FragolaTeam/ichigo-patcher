//! # ichigo-patcher
//!
//! Modular, hardened Rust implementation of the [HDiffPatch](https://github.com/sisong/HDiffPatch)
//! patch formats (`HDIFF13`, `HDIFF19` directory diffs, `HDIFFSF20`, `HDIFFW26`) plus Kuro's `KrDiff`.
//! Derived from `hdiffpatch-rs` by TukanDev (MIT).
//!
//! ```no_run
//! use ichigo_patcher::{Patcher, PatchOptions};
//!
//! # fn main() -> ichigo_patcher::Result<()> {
//! // The format is detected from the diff header.
//! let patcher = Patcher::open("old.bin", "update.hdiff", "new.bin")?
//!     .with_options(PatchOptions::auto());
//! println!("{}", patcher.info()?);
//! patcher.apply()?;
//! # Ok(()) }
//! ```
//!
//! ## Design goals
//! * **Modular**: codecs, digests and the KrDiff format are Cargo features.
//! * **Safe**: `unsafe` is forbidden; diffs are treated as hostile (path traversal, allocation
//!   bombs, out-of-range covers and truncated streams all return [`Error`], never panic);
//!   single-file output is written to a temporary file and renamed on success.
//! * **Fast**: deferred-reduction Adler checksums, optional multi-threaded pipelines, LTO builds.
#![forbid(unsafe_code)]
#![cfg_attr(not(feature = "krdiff"), allow(dead_code))]

mod safety;
mod utils;

mod auto;
pub mod error;
pub mod patchers;

pub use auto::Patcher;
pub use error::{Error, Result};
#[cfg(feature = "krdiff")]
pub use patchers::KrDiff;
pub use patchers::{DiffFormat, DiffInfo, HDiff, PatchOptions};

/// Everything most callers need.
pub mod prelude {
    #[cfg(feature = "krdiff")]
    pub use crate::KrDiff;
    pub use crate::{DiffFormat, DiffInfo, Error, HDiff, PatchOptions, Patcher, Result};
}
