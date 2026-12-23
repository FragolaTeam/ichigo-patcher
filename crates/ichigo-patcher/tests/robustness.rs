//! Hostile-input tests: a patch is untrusted, so damaged or crafted diffs must produce an
//! `Err`, never a panic, a hang or a half-written destination file.
mod common;

use ichigo_patcher::{Error, HDiff};
use std::fs;
use std::path::PathBuf;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ichigo-robust-{}-{}", std::process::id(), name));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// Tiny deterministic generator so failures are reproducible.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

#[test]
fn missing_inputs_are_errors() {
    let d = tmp("missing");
    let err = HDiff::new(d.join("nope.bin"), d.join("nope.hdiff"), d.join("out.bin"))
        .try_apply()
        .unwrap_err();
    assert!(matches!(err, Error::Io(_)), "{err}");
}

#[test]
fn garbage_diff_is_rejected_and_leaves_no_output() {
    let d = tmp("garbage");
    fs::write(d.join("old.bin"), b"hello world").unwrap();
    fs::write(d.join("bad.hdiff"), vec![0xA5u8; 4096]).unwrap();
    let err = HDiff::new(d.join("old.bin"), d.join("bad.hdiff"), d.join("out.bin"))
        .try_apply()
        .unwrap_err();
    let _ = err;
    assert!(!d.join("out.bin").exists());
    assert!(!d.join("out.bin.ichigo-tmp").exists());
}

/// Truncates and bit-flips real upstream-generated diffs. Needs the corpus (HDIFFPATCH_TV).
#[test]
fn mutated_upstream_diffs_never_panic() {
    if common::skip_no_corpus("mutated_upstream_diffs_never_panic") {
        return;
    }
    let data = common::tv_dir().join("data");
    let work = tmp("mutate");
    let mut rng = Lcg(0xBE44);
    let mut cases = 0usize;
    for v in common::manifest().into_iter().filter(|v| v.kind == "file") {
        let diff = data.join(format!("{}.hdiff", v.name));
        let old = data.join(&v.old);
        let (Ok(bytes), Ok(old_meta)) = (fs::read(&diff), fs::metadata(&old)) else {
            continue;
        };
        if bytes.len() > 4 << 20 || old_meta.len() > 16 << 20 {
            continue;
        }

        let mut variants: Vec<Vec<u8>> = Vec::new();
        for frac in [0usize, 1, 2, 5, 17, 50, 90, 99] {
            variants.push(bytes[..bytes.len() * frac / 100].to_vec());
        }
        for _ in 0..12 {
            let mut m = bytes.clone();
            // Concentrate on the header, where sizes and counts live, then anywhere.
            let span = if rng.next() % 2 == 0 {
                m.len().min(160)
            } else {
                m.len()
            };
            if span == 0 {
                continue;
            }
            for _ in 0..(1 + rng.next() % 3) {
                let i = (rng.next() as usize) % span;
                m[i] ^= 1 << (rng.next() % 8);
            }
            variants.push(m);
        }
        for (n, m) in variants.iter().enumerate() {
            let bad = work.join(format!("{}-{n}.hdiff", v.name));
            let out = work.join(format!("{}-{n}.out", v.name));
            fs::write(&bad, m).unwrap();
            let r = HDiff::new(&old, &bad, &out).try_apply();
            if r.is_err() {
                assert!(
                    !out.exists(),
                    "{}: failed patch left an output behind",
                    v.name
                );
            }
            let _ = fs::remove_file(&bad);
            let _ = fs::remove_file(&out);
            cases += 1;
        }
    }
    eprintln!("mutated diffs exercised: {cases}");
    assert!(cases > 0);
}

#[cfg(feature = "krdiff-create")]
#[test]
fn mutated_krdiff_never_panics_and_stays_in_dest() {
    use ichigo_patcher::KrDiff;
    let d = tmp("krmut");
    let (old, new, out) = (d.join("old"), d.join("new"), d.join("out"));
    for dir in [&old, &new] {
        fs::create_dir_all(dir.join("sub")).unwrap();
    }
    let mut rng = Lcg(7);
    let blob: Vec<u8> = (0..50_000).map(|_| rng.next() as u8).collect();
    fs::write(old.join("a.bin"), &blob).unwrap();
    fs::write(old.join("sub/b.bin"), &blob[..20_000]).unwrap();
    let mut changed = blob.clone();
    changed[1000..1100].fill(9);
    fs::write(new.join("a.bin"), &changed).unwrap();
    fs::write(new.join("sub/c.bin"), b"brand new file").unwrap();

    let diff = d.join("p.krpdiff");
    KrDiff::new(&old, &diff, &new).try_create().unwrap();
    let good = fs::read(&diff).unwrap();

    // Sanity: the untouched diff round-trips.
    KrDiff::new(&old, &diff, &out).try_apply().unwrap();
    assert_eq!(fs::read(out.join("a.bin")).unwrap(), changed);

    let sentinel = d.join("SENTINEL");
    fs::write(&sentinel, b"keep").unwrap();
    for i in 0..300 {
        let mut m = good.clone();
        if i < 8 {
            m.truncate(m.len() * (i + 1) / 9);
        } else {
            let span = if i % 2 == 0 {
                m.len().min(200)
            } else {
                m.len()
            };
            let p = (rng.next() as usize) % span;
            m[p] ^= 1 << (rng.next() % 8);
        }
        let bad = d.join("bad.krpdiff");
        fs::write(&bad, &m).unwrap();
        let dest = d.join(format!("dest{}", i % 3));
        let _ = KrDiff::new(&old, &bad, &dest).try_apply(); // Ok or Err, but never a panic
    }
    assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
}

#[test]
fn tmp_file_does_not_survive_failure() {
    let d = tmp("tmpfile");
    fs::write(d.join("old.bin"), vec![1u8; 100]).unwrap();
    let mut bad = b"HDIFF13&zstd\0".to_vec();
    bad.extend_from_slice(&[0xFF; 40]);
    fs::write(d.join("bad.hdiff"), bad).unwrap();
    let _ = HDiff::new(d.join("old.bin"), d.join("bad.hdiff"), d.join("out.bin")).try_apply();
    assert!(!d.join("out.bin").exists());
    assert!(!d.join("out.bin.ichigo-tmp").exists());
}
