//! A diff that needs a codec this build lacks must be refused up front.
//! Only meaningful when the codec is compiled out, so the test is gated on that.
#![cfg(not(feature = "codec-zstd"))]

use std::fs;

use ichigo_patcher::{Error, HDiff};

fn scratch(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("ichigo-patcher-pre-{name}"));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// `HDIFF13&zstd` with an empty old/new file and a cover section declared as zstd-compressed.
fn hdiff13(compressed_cover: u8) -> Vec<u8> {
    let mut v = b"HDIFF13&zstd\0".to_vec();
    // newSize, oldSize, coverCount, then (size, compressedSize) for cover, rleCtrl, rleCode, newData.
    v.extend_from_slice(&[0, 0, 0, 1, compressed_cover, 0, 0, 0, 0, 0, 0]);
    v.push(0); // one stored cover byte
    v
}

#[test]
fn compressed_section_without_codec_is_unsupported_before_writing() {
    let dir = scratch("compressed");
    let (old, diff, out) = (dir.join("old"), dir.join("d.hdiff"), dir.join("out"));
    fs::write(&old, b"").unwrap();
    fs::write(&diff, hdiff13(1)).unwrap();
    let err = HDiff::new(&old, &diff, &out)
        .try_apply()
        .expect_err("zstd is not built in");
    match err {
        Error::Unsupported(m) => assert!(m.contains("zstd"), "{m}"),
        other => panic!("expected Unsupported, got {other}"),
    }
    assert!(!out.exists(), "nothing may be created");
    assert!(
        !dir.join("out.ichigo-tmp").exists(),
        "no temp file may be left behind"
    );
}

#[test]
fn naming_a_codec_without_using_it_still_applies() {
    let dir = scratch("stored");
    let (old, diff, out) = (dir.join("old"), dir.join("d.hdiff"), dir.join("out"));
    fs::write(&old, b"").unwrap();
    fs::write(&diff, hdiff13(0)).unwrap();
    HDiff::new(&old, &diff, &out)
        .try_apply()
        .expect("all sections stored: no codec needed");
    assert_eq!(fs::read(&out).unwrap(), b"");
}
