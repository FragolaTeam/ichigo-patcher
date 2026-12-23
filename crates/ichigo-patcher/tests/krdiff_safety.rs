//! KrDiff: edge cases that must not silently produce wrong output or destroy the source.
#![cfg(feature = "krdiff-create")]
use std::fs;
use std::path::{Path, PathBuf};

use ichigo_patcher::{Error, KrDiff};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ichigo-patcher-krsafe-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(root: &Path, rel: &str, data: &[u8]) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

fn rnd(n: usize, seed: u64) -> Vec<u8> {
    let mut s = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    (0..n)
        .map(|_| {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (s >> 33) as u8
        })
        .collect()
}

fn make_diff(old: &Path, new: &Path, diff: &Path) {
    KrDiff::new(old, diff, new).try_create().expect("create");
}

/// F4: a fresh-install style patch (no old files at all) must produce the real new files,
/// never zero-filled placeholders.
#[test]
fn empty_old_tree_produces_the_new_files() {
    let base = scratch("emptyold");
    let (old, new, out, diff) = (
        base.join("old"),
        base.join("new"),
        base.join("out"),
        base.join("p.krpdiff"),
    );
    fs::create_dir_all(&old).unwrap();
    let a = rnd(70_000, 1);
    let b = rnd(30_000, 2);
    write(&new, "a.bin", &a);
    write(&new, "sub/b.bin", &b);
    make_diff(&old, &new, &diff);

    KrDiff::new(&old, &diff, &out).try_apply().expect("apply");
    assert!(
        fs::read(out.join("a.bin")).unwrap() == a,
        "a.bin differs from the source tree"
    );
    assert!(
        fs::read(out.join("sub/b.bin")).unwrap() == b,
        "sub/b.bin differs from the source tree"
    );
}

/// Nothing to write: still succeeds and creates the declared (empty) directories.
#[test]
fn empty_new_tree_is_a_no_op() {
    let base = scratch("emptynew");
    let (old, new, out, diff) = (
        base.join("old"),
        base.join("new"),
        base.join("out"),
        base.join("p.krpdiff"),
    );
    write(&old, "gone.bin", &rnd(10_000, 3));
    fs::create_dir_all(&new).unwrap();
    make_diff(&old, &new, &diff);
    KrDiff::new(&old, &diff, &out).try_apply().expect("apply");
    assert!(fs::read_dir(&out).unwrap().next().is_none());
}

/// F5: source == destination would truncate files the patch still has to read.
#[test]
fn in_place_apply_is_refused_and_leaves_the_source_untouched() {
    let base = scratch("inplace");
    let (old, new, diff) = (base.join("old"), base.join("new"), base.join("p.krpdiff"));
    let a = rnd(90_000, 4);
    write(&old, "a.bin", &a);
    let mut edited = a.clone();
    edited[1000..1400].copy_from_slice(&rnd(400, 5));
    write(&new, "a.bin", &edited);
    make_diff(&old, &new, &diff);

    let err = KrDiff::new(&old, &diff, &old)
        .try_apply()
        .expect_err("in-place must be refused");
    assert!(matches!(err, Error::Unsupported(_)), "got {err}");
    assert!(
        fs::read(old.join("a.bin")).unwrap() == a,
        "the source file must be untouched"
    );
}

/// The same-tree guard must not get in the way of a normal patch into a fresh directory.
#[test]
fn separate_destination_still_works() {
    let base = scratch("separate");
    let (old, new, out, diff) = (
        base.join("old"),
        base.join("new"),
        base.join("out"),
        base.join("p.krpdiff"),
    );
    let a = rnd(60_000, 6);
    write(&old, "a.bin", &a);
    let mut edited = a.clone();
    edited[500..900].copy_from_slice(&rnd(400, 7));
    write(&new, "a.bin", &edited);
    make_diff(&old, &new, &diff);
    KrDiff::new(&old, &diff, &out).try_apply().unwrap();
    assert!(
        fs::read(out.join("a.bin")).unwrap() == edited,
        "patched file differs"
    );
}

/// Failures name the phase they happened in, and a failed `validate` leaves no output behind.
#[test]
fn errors_name_the_phase_and_validation_failures_write_no_files() {
    let base = scratch("phase");
    let (old, new, out, diff) = (
        base.join("old"),
        base.join("new"),
        base.join("out"),
        base.join("p.krpdiff"),
    );
    let a = rnd(40_000, 8);
    write(&old, "a.bin", &a);
    write(&new, "a.bin", &rnd(40_000, 9));
    make_diff(&old, &new, &diff);

    // The old file no longer has the size the patch was made against.
    let mut longer = a.clone();
    longer.push(0);
    write(&old, "a.bin", &longer);

    let err = KrDiff::new(&old, &diff, &out)
        .try_apply()
        .expect_err("old size changed");
    assert!(err.to_string().contains("(phase: validate)"), "{err}");
    // The destination directory itself may exist (the wrapper creates it); no file may be in it.
    assert!(
        !out.exists() || fs::read_dir(&out).unwrap().next().is_none(),
        "no output file may be created when validation fails"
    );
}
