//! `ichigo-patcher` — command line front-end for ichigo-patcher.

use std::path::PathBuf;
use std::process::ExitCode;

use ichigo_patcher::{KrDiff, PatchOptions, Patcher};

const USAGE: &str = "\
ichigo-patcher — apply and inspect HDiffPatch / KrDiff patches

USAGE:
  ichigo-patcher apply  [OPTIONS] <old> <diff> <new>   apply a patch (format auto-detected)
  ichigo-patcher info   [--json] <diff>                print what a patch contains (--json: one JSON object)
  ichigo-patcher create <old-dir> <new-dir> <diff>     build a KrDiff directory patch

OPTIONS (apply):
  -j, --threads <N>     worker threads (default 1; 'auto' = one per core, max 8)
      --budget <MiB>    pipeline memory budget (default 64)
      --allow-unverified  apply even if the diff's digest type is unavailable
      --no-fsync        skip flushing the output to disk before it replaces the destination
  -h, --help            show this help

EXIT CODES:
  0 ok               4 invalid patch / size mismatch   7 unsafe path in the patch
  1 other failure    5 checksum mismatch               8 resource limit exceeded
  2 usage error      6 unsupported: codec, digest or format not in this build,
  3 I/O error          or source and destination overlap
";

/// A failure with the exit code scripts and agents can branch on (see `EXIT CODES` in the usage).
struct CliError {
    code: u8,
    msg: String,
}

impl From<String> for CliError {
    /// Plain strings are argument/usage problems.
    fn from(msg: String) -> Self {
        CliError { code: 2, msg }
    }
}

impl From<&str> for CliError {
    fn from(msg: &str) -> Self {
        CliError {
            code: 2,
            msg: msg.to_string(),
        }
    }
}

impl From<ichigo_patcher::Error> for CliError {
    fn from(e: ichigo_patcher::Error) -> Self {
        use ichigo_patcher::Error as E;
        let code = match &e {
            E::Io(_) => 3,
            E::InvalidPatch(_) | E::SizeMismatch(_) => 4,
            E::ChecksumMismatch(_) => 5,
            E::Unsupported(_) => 6,
            E::UnsafePath(_) => 7,
            E::LimitExceeded(_) => 8,
            _ => 1, // `Error` is non-exhaustive
        };
        CliError {
            code,
            msg: e.to_string(),
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ichigo-patcher: {}", e.msg);
            ExitCode::from(e.code)
        }
    }
}

fn run() -> Result<(), CliError> {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().ok_or_else(|| USAGE.to_string())?;
    let rest: Vec<String> = args.collect();
    match cmd.as_str() {
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            Ok(())
        }
        "info" => {
            let json = rest.iter().any(|a| a == "--json");
            let rest: Vec<String> = rest.into_iter().filter(|a| a != "--json").collect();
            let [diff] = positional::<1>(&rest)?;
            let info = Patcher::open(PathBuf::new(), diff, PathBuf::new())?.info()?;
            if json {
                println!("{}", info_json(&info));
            } else {
                println!("{info}");
            }
            Ok(())
        }
        "create" => {
            let [old, new, diff] = positional::<3>(&rest)?;
            Ok(KrDiff::new(old, diff, new).try_create()?)
        }
        "apply" => {
            let (opts, files) = parse_apply(&rest)?;
            let [old, diff, new] = positional::<3>(&files)?;
            Ok(Patcher::open(old, diff, new)?.with_options(opts).apply()?)
        }
        other => Err(format!("unknown command '{other}'\n\n{USAGE}").into()),
    }
}

fn positional<const N: usize>(args: &[String]) -> Result<[PathBuf; N], String> {
    if args.len() != N {
        return Err(format!(
            "expected {N} path argument(s), got {}\n\n{USAGE}",
            args.len()
        ));
    }
    Ok(std::array::from_fn(|i| PathBuf::from(&args[i])))
}

/// Machine-readable `info` output: one JSON object on one line, fixed key order, `null` for
/// fields that do not apply to the format. Hand-written so the CLI needs no JSON dependency.
fn info_json(i: &ichigo_patcher::DiffInfo) -> String {
    fn s(v: &str) -> String {
        let mut o = String::with_capacity(v.len() + 2);
        o.push('"');
        for c in v.chars() {
            match c {
                '"' => o.push_str("\\\""),
                '\\' => o.push_str("\\\\"),
                '\n' => o.push_str("\\n"),
                '\r' => o.push_str("\\r"),
                '\t' => o.push_str("\\t"),
                c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
                c => o.push(c),
            }
        }
        o.push('"');
        o
    }
    fn n(v: Option<u64>) -> String {
        v.map_or("null".to_string(), |v| v.to_string())
    }
    format!(
        "{{\"format\":{},\"is_directory\":{},\"compression\":{},\"checksum\":{},\"old_size\":{},\"new_size\":{},\"cover_count\":{},\"window_count\":{},\"old_file_count\":{},\"new_file_count\":{}}}",
        s(&i.format.to_string()),
        i.is_directory,
        s(&i.compression),
        s(&i.checksum),
        i.old_size,
        i.new_size,
        i.cover_count,
        n(i.window_count),
        n(i.old_file_count),
        n(i.new_file_count),
    )
}

/// How many worker threads `--threads` asked for.
enum Threads {
    Auto,
    Count(usize),
}

/// Options are collected first and combined once at the end, so the order of the flags on the
/// command line never changes the result (`--allow-unverified -j auto` == `-j auto --allow-unverified`).
fn parse_apply(args: &[String]) -> Result<(PatchOptions, Vec<String>), String> {
    let mut threads: Option<Threads> = None;
    let mut budget: Option<usize> = None;
    let mut allow_unverified = false;
    let mut fsync = true;
    let mut files = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-j" | "--threads" => {
                let v = it.next().ok_or("--threads needs a value")?;
                threads = Some(if v == "auto" {
                    Threads::Auto
                } else {
                    Threads::Count(v.parse().map_err(|_| format!("bad thread count '{v}'"))?)
                });
            }
            "--budget" => {
                let v: usize = it
                    .next()
                    .ok_or("--budget needs a value")?
                    .parse()
                    .map_err(|_| "bad --budget value")?;
                budget = Some(v.checked_mul(1 << 20).ok_or("--budget too large")?);
            }
            "--allow-unverified" => allow_unverified = true,
            "--no-fsync" => fsync = false,
            s if s.starts_with('-') && s.len() > 1 => return Err(format!("unknown option '{s}'")),
            _ => files.push(a.clone()),
        }
    }
    let mut opts = match threads {
        Some(Threads::Auto) => PatchOptions::auto(),
        Some(Threads::Count(n)) => PatchOptions::default().with_threads(n),
        None => PatchOptions::default(),
    };
    if let Some(bytes) = budget {
        opts = opts.with_memory_budget(bytes);
    }
    Ok((
        opts.with_allow_unverified(allow_unverified)
            .with_fsync(fsync),
        files,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn flag_order_does_not_matter() {
        let (a, fa) = parse_apply(&args(&[
            "--allow-unverified",
            "--budget",
            "8",
            "-j",
            "auto",
            "o",
            "d",
            "n",
        ]))
        .unwrap();
        let (b, fb) = parse_apply(&args(&[
            "-j",
            "auto",
            "--budget",
            "8",
            "--allow-unverified",
            "o",
            "d",
            "n",
        ]))
        .unwrap();
        assert!(a.allow_unverified && b.allow_unverified);
        assert_eq!(a.memory_budget, 8 << 20);
        assert_eq!(b.memory_budget, 8 << 20);
        assert_eq!(a.threads, b.threads);
        assert_eq!(fa, fb);
    }

    fn sample() -> ichigo_patcher::DiffInfo {
        let mut i = ichigo_patcher::DiffInfo::new(ichigo_patcher::DiffFormat::HDiffW26);
        i.is_directory = true;
        i.compression = "zstd".into();
        i.old_size = 10;
        i.new_size = 20;
        i.cover_count = 3;
        i.window_count = Some(4);
        i.old_file_count = Some(1);
        i
    }

    #[test]
    fn info_json_has_a_fixed_shape() {
        assert_eq!(
            info_json(&sample()),
            r#"{"format":"HDIFFW26","is_directory":true,"compression":"zstd","checksum":"","old_size":10,"new_size":20,"cover_count":3,"window_count":4,"old_file_count":1,"new_file_count":null}"#
        );
    }

    #[test]
    fn info_json_escapes_untrusted_names() {
        let mut i = sample();
        i.compression = "a\"b\\c\nd\u{1}".into();
        let j = info_json(&i);
        assert!(j.contains(r#""compression":"a\"b\\c\nd\u0001""#), "{j}");
    }

    #[test]
    fn exit_codes_follow_the_error_kind() {
        use ichigo_patcher::Error as E;
        let code = |e: E| CliError::from(e).code;
        assert_eq!(code(E::Io(std::io::Error::other("x"))), 3);
        assert_eq!(code(E::InvalidPatch("x".into())), 4);
        assert_eq!(code(E::SizeMismatch("x".into())), 4);
        assert_eq!(code(E::ChecksumMismatch("x".into())), 5);
        assert_eq!(code(E::Unsupported("x".into())), 6);
        assert_eq!(code(E::UnsafePath("x".into())), 7);
        assert_eq!(code(E::LimitExceeded("x".into())), 8);
        assert_eq!(CliError::from("bad flag").code, 2);
    }

    #[test]
    fn defaults_and_errors_are_unchanged() {
        let (o, f) = parse_apply(&args(&["o", "d", "n"])).unwrap();
        let d = PatchOptions::default();
        assert_eq!(
            (o.threads, o.memory_budget, o.allow_unverified, o.fsync),
            (d.threads, d.memory_budget, d.allow_unverified, d.fsync)
        );
        assert_eq!(f.len(), 3);
        assert_eq!(parse_apply(&args(&["-j", "4"])).unwrap().0.threads, 4);
        assert!(
            !parse_apply(&args(&["--no-fsync", "o", "d", "n"]))
                .unwrap()
                .0
                .fsync
        );
        assert!(o.fsync, "durable by default");
        assert!(parse_apply(&args(&["-j"])).is_err());
        assert!(parse_apply(&args(&["-j", "x"])).is_err());
        assert!(parse_apply(&args(&["--bogus"])).is_err());
    }
}
