//! Defensive helpers: patches are untrusted input.

use crate::error::{Error, Result};
use std::path::{Component, Path, PathBuf};

/// Largest single buffer a patch header may make us allocate (1 GiB).
pub const MAX_BUFFER: u64 = 1 << 30;
/// Upper bound for `Vec::with_capacity` hints taken from a header.
const MAX_PREALLOC: usize = 1 << 16;

/// Joins `rel` (a path stored inside a diff) onto `base`, refusing anything that
/// could leave `base`: absolute paths, drive prefixes, `..` components and NULs.
pub(crate) fn safe_join(base: &Path, rel: &str) -> Result<PathBuf> {
    if rel.contains('\0') {
        return Err(Error::UnsafePath(format!("{rel:?} contains NUL")));
    }
    let mut out = base.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(Error::UnsafePath(rel.to_string()));
            }
        }
    }
    Ok(out)
}

/// Refuses a directory patch that would truncate a file it still has to read.
///
/// Output files are opened with `truncate(true)` before the old data is consumed, so a new file
/// that resolves to the same file as an old one (source == destination, or a link into it) is
/// destroyed first and the patch then fails on garbage. Paths that do not exist yet cannot clash.
/// Pure additions into an existing tree are unaffected: only a real collision is refused.
pub(crate) fn ensure_no_clobber(old: &[PathBuf], new: &[PathBuf]) -> Result<()> {
    use std::collections::HashSet;
    let sources: HashSet<PathBuf> = old
        .iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect();
    if sources.is_empty() {
        return Ok(());
    }
    for p in new {
        if std::fs::canonicalize(p).is_ok_and(|c| sources.contains(&c)) {
            return Err(Error::Unsupported(format!(
                "the patch would overwrite its own source file {} (source and destination overlap); apply it into a separate directory",
                p.display()
            )));
        }
    }
    Ok(())
}

/// Capacity hint that cannot be abused to pre-allocate gigabytes.
pub(crate) fn prealloc(count: u64) -> usize {
    (count as usize).min(MAX_PREALLOC)
}

/// Zero-filled buffer whose size comes from untrusted data: bounded and fallible.
pub(crate) fn zeroed(len: u64, what: &str) -> Result<Vec<u8>> {
    if len > MAX_BUFFER {
        return Err(Error::LimitExceeded(format!(
            "{what} of {len} bytes exceeds the {MAX_BUFFER} byte limit"
        )));
    }
    let len = len as usize;
    // Probe first so an unsatisfiable request is an error, not an abort; then take a lazily
    // zeroed allocation (pages are only touched when the patch really uses them).
    let mut probe: Vec<u8> = Vec::new();
    probe
        .try_reserve_exact(len)
        .map_err(|_| Error::LimitExceeded(format!("cannot allocate {len} bytes for {what}")))?;
    drop(probe);
    Ok(vec![0u8; len])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_escapes() {
        let b = Path::new("/out");
        assert!(safe_join(b, "../x").is_err());
        assert!(safe_join(b, "a/../../x").is_err());
        assert!(safe_join(b, "/etc/passwd").is_err());
        assert!(safe_join(b, "a\0b").is_err());
        assert_eq!(safe_join(b, "a/b.txt").unwrap(), Path::new("/out/a/b.txt"));
        assert_eq!(safe_join(b, "dir/").unwrap(), Path::new("/out/dir"));
        assert_eq!(safe_join(b, "").unwrap(), Path::new("/out"));
    }
    #[test]
    fn clobber_guard_only_refuses_real_collisions() {
        let root = std::env::temp_dir().join("ichigo-patcher-clobber");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::write(root.join("a/x"), b"x").unwrap();
        std::fs::write(root.join("a/y"), b"y").unwrap();
        let x = root.join("a/x");
        // Same file through a different spelling is still the same file.
        let x_dots = root.join("a/../a/x");
        assert!(matches!(
            ensure_no_clobber(std::slice::from_ref(&x), &[x_dots]),
            Err(Error::Unsupported(_))
        ));
        // Different file in the same tree, a file that does not exist yet, and an empty source list are fine.
        assert!(ensure_no_clobber(std::slice::from_ref(&x), &[root.join("a/y")]).is_ok());
        assert!(ensure_no_clobber(std::slice::from_ref(&x), &[root.join("a/new")]).is_ok());
        assert!(ensure_no_clobber(&[], &[x]).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn alloc_is_bounded() {
        assert!(zeroed(MAX_BUFFER + 1, "x").is_err());
        assert_eq!(zeroed(16, "x").unwrap().len(), 16);
    }
}
