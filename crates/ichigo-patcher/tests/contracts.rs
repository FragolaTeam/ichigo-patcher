//! Public contracts of the crate: what callers (the launcher, the CLI, agents) may rely on.
//! The prose version is docs/CONTRACTS.md; every claim there that is about behaviour has a test here.
use std::fs;
use std::path::PathBuf;

use ichigo_patcher::{DiffFormat, DiffInfo, Error, HDiff, PatchOptions, Patcher};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ichigo-patcher-contracts-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

// ---- PatchOptions ---------------------------------------------------------------------------

#[test]
fn options_defaults_are_safe_and_documented() {
    let d = PatchOptions::default();
    assert_eq!(d.threads, 1, "default is single-threaded");
    assert_eq!(d.memory_budget, 64 << 20);
    assert!(
        !d.allow_unverified,
        "an integrity check that cannot run is an error unless the caller opts out"
    );
    let auto = PatchOptions::auto();
    assert!(
        (1..=8).contains(&auto.threads),
        "auto() uses 1..=8 workers, got {}",
        auto.threads
    );
    assert!(
        !PatchOptions::single_threaded()
            .pipeline(64 * 1024)
            .is_threaded()
    );
}

#[test]
fn options_never_produce_an_invalid_pipeline() {
    assert_eq!(
        PatchOptions::default().with_threads(0).threads,
        1,
        "with_threads clamps to 1"
    );
    // The fields are public, so a caller can bypass the builder: the pipeline must still cope.
    let mut raw = PatchOptions::default().with_memory_budget(0);
    raw.threads = 0;
    assert!(!raw.pipeline(64 * 1024).is_threaded());
    // A budget too small for two buffers per stage falls back to one thread instead of overrunning it.
    let tiny = PatchOptions::default()
        .with_threads(8)
        .with_memory_budget(1024);
    assert!(!tiny.pipeline(256 * 1024).is_threaded());
    let roomy = PatchOptions::default()
        .with_threads(4)
        .with_memory_budget(64 << 20);
    assert!(roomy.pipeline(256 * 1024).is_threaded());
}

// ---- Error ----------------------------------------------------------------------------------

#[test]
fn io_errors_map_to_typed_errors_and_back() {
    use std::io::{Error as IoError, ErrorKind as K};
    assert!(matches!(
        Error::from(IoError::new(K::InvalidData, "x")),
        Error::InvalidPatch(_)
    ));
    assert!(matches!(
        Error::from(IoError::new(K::UnexpectedEof, "x")),
        Error::InvalidPatch(_)
    ));
    assert!(matches!(
        Error::from(IoError::new(K::Unsupported, "x")),
        Error::Unsupported(_)
    ));
    assert!(matches!(
        Error::from(IoError::new(K::NotFound, "x")),
        Error::Io(_)
    ));
    assert!(matches!(
        Error::from(IoError::new(K::StorageFull, "x")),
        Error::Io(_)
    ));
    // A typed error tunnelled through io::Error (how the internals pass it around) comes back intact.
    let tunnelled: IoError = Error::ChecksumMismatch("a.bin".into()).into();
    assert!(matches!(Error::from(tunnelled), Error::ChecksumMismatch(m) if m == "a.bin"));
    // An I/O error keeps its kind when it travels through the typed error.
    let io: IoError = Error::Io(IoError::new(K::PermissionDenied, "no")).into();
    assert_eq!(io.kind(), K::PermissionDenied);
    // Messages are prefixed by category so logs are greppable.
    assert!(
        Error::UnsafePath("../x".into())
            .to_string()
            .starts_with("unsafe path in patch: ")
    );
    assert!(
        Error::ChecksumMismatch("x".into())
            .to_string()
            .starts_with("checksum mismatch: ")
    );
}

#[test]
fn single_file_output_is_flushed_to_disk_by_default() {
    assert!(PatchOptions::default().fsync);
    assert!(PatchOptions::auto().fsync);
    assert!(PatchOptions::single_threaded().fsync);
    assert!(!PatchOptions::default().with_fsync(false).fsync);
}

// ---- DiffInfo -------------------------------------------------------------------------------

#[test]
fn diff_info_display_is_stable() {
    let mut i = DiffInfo::new(DiffFormat::HDiffW26);
    i.compression = "zstd".into();
    i.old_size = 10;
    i.new_size = 20;
    i.cover_count = 3;
    i.window_count = Some(2);
    assert_eq!(
        i.to_string(),
        "HDIFFW26 old=10 new=20 covers=3 compression=zstd checksum=none windows=2"
    );
    i.format = DiffFormat::KrDiff;
    i.is_directory = true;
    i.window_count = None;
    i.old_file_count = Some(4);
    i.new_file_count = Some(5);
    assert_eq!(
        i.to_string(),
        "KRDIFF (directory) old=10 new=20 covers=3 compression=zstd checksum=none files=4->5"
    );
}

#[test]
fn missing_or_foreign_files_fail_with_typed_errors() {
    let dir = scratch("foreign");
    assert!(matches!(
        Patcher::detect(dir.join("nope.bin")),
        Err(Error::Io(_))
    ));
    fs::write(dir.join("junk.bin"), b"this is not a diff").unwrap();
    assert!(matches!(
        Patcher::detect(dir.join("junk.bin")),
        Err(Error::InvalidPatch(_))
    ));
}

#[test]
fn a_header_with_a_negative_size_is_rejected_not_reported_as_zero() {
    // HDIFF13, new size = 2^63 (a 10-group varint that wraps to a negative i64), old size 0, then zeros.
    let mut bytes = b"HDIFF13&\0".to_vec();
    bytes.extend_from_slice(&[0x81, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x00]);
    bytes.extend_from_slice(&[0u8; 16]);
    let dir = scratch("negative");
    let diff = dir.join("neg.hdiff");
    fs::write(&diff, &bytes).unwrap();
    match HDiff::new(dir.join("old"), &diff, dir.join("new")).info() {
        Err(Error::InvalidPatch(m)) => assert!(m.contains("negative"), "{m}"),
        other => panic!("expected InvalidPatch about a negative size, got {other:?}"),
    }
}

// ---- KrDiff dispatch ------------------------------------------------------------------------

#[cfg(feature = "krdiff-create")]
mod krdiff {
    use super::*;
    use ichigo_patcher::KrDiff;
    use std::path::Path;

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

    fn fixture(name: &str, diff_name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = scratch(name);
        let (old, new) = (base.join("old"), base.join("new"));
        fs::create_dir_all(old.join("sub")).unwrap();
        fs::create_dir_all(new.join("sub")).unwrap();
        fs::write(old.join("a.bin"), rnd(70_000, 1)).unwrap();
        fs::write(new.join("a.bin"), rnd(80_000, 2)).unwrap();
        fs::write(new.join("sub/b.bin"), rnd(10_000, 3)).unwrap();
        let diff = base.join(diff_name);
        KrDiff::new(&old, &diff, &new).try_create().unwrap();
        (old, new, diff)
    }

    fn same_tree(a: &Path, b: &Path) {
        for rel in ["a.bin", "sub/b.bin"] {
            assert_eq!(
                fs::read(a.join(rel)).unwrap(),
                fs::read(b.join(rel)).unwrap(),
                "{rel}"
            );
        }
    }

    #[test]
    fn patcher_applies_a_kr_diff_exactly_like_kr_diff() {
        let (old, new, diff) = fixture("kr-dispatch", "update.krpdiff");
        assert_eq!(Patcher::detect(&diff).unwrap(), DiffFormat::KrDiff);
        let patcher =
            Patcher::open(&old, &diff, new.parent().unwrap().join("via-patcher")).unwrap();
        let info = patcher.info().unwrap();
        assert_eq!(
            (info.format, info.is_directory, info.new_file_count),
            (DiffFormat::KrDiff, true, Some(2))
        );
        patcher.apply().unwrap();

        let direct = new.parent().unwrap().join("via-kr");
        KrDiff::new(&old, &diff, &direct).try_apply().unwrap();
        same_tree(&new.parent().unwrap().join("via-patcher"), &direct);
        same_tree(&direct, &new);
    }

    #[test]
    fn extension_matching_is_case_insensitive_and_only_for_kr_extensions() {
        let (_, _, diff) = fixture("kr-ext", "update.KRDIFF");
        assert_eq!(Patcher::detect(&diff).unwrap(), DiffFormat::KrDiff);
        // KrDiff and HDIFF19 share a header, so without the extension the header decides: HDIFF.
        // This pins the documented limitation (docs/CONTRACTS.md, "Format detection").
        let renamed = diff.with_file_name("update.bin");
        fs::copy(&diff, &renamed).unwrap();
        assert_eq!(Patcher::detect(&renamed).unwrap(), DiffFormat::HDiff13);
    }

    #[test]
    fn a_kr_named_file_that_is_not_a_kr_diff_falls_back_to_header_detection() {
        let dir = scratch("kr-fake");
        let fake = dir.join("x.krpdiff");
        fs::write(&fake, b"not a diff at all").unwrap();
        assert!(matches!(
            Patcher::detect(&fake),
            Err(Error::InvalidPatch(_))
        ));
    }
}

#[cfg(not(feature = "krdiff"))]
#[test]
fn without_the_krdiff_feature_a_kr_file_is_refused_up_front() {
    let dir = scratch("kr-off");
    let diff = dir.join("x.krpdiff");
    fs::write(&diff, b"HDIFF19&zstd&fadler64\0").unwrap();
    assert_eq!(Patcher::detect(&diff).unwrap(), DiffFormat::KrDiff);
    assert!(matches!(
        Patcher::open(dir.join("old"), &diff, dir.join("out")),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        Patcher::detect(dir.join("missing.krdiff")),
        Err(Error::Io(_))
    ));
}
