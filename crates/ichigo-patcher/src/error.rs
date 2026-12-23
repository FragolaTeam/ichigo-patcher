//! Typed errors for every fallible ichigo-patcher operation.

use std::fmt;
use std::io;

/// Convenience alias used across the crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Everything that can go wrong while inspecting, applying or creating a diff.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Underlying I/O failure (missing file, permissions, disk full, ...).
    Io(io::Error),
    /// The diff is malformed, truncated or internally inconsistent.
    InvalidPatch(String),
    /// The diff uses a codec, checksum or feature this build does not provide.
    Unsupported(String),
    /// The diff references a path that would escape the target directory.
    UnsafePath(String),
    /// A size declared by the diff does not match the real data.
    SizeMismatch(String),
    /// A digest stored in the diff does not match the produced data.
    ChecksumMismatch(String),
    /// The diff asks for more memory than ichigo-patcher is willing to allocate.
    LimitExceeded(String),
}

impl Error {
    /// Notes which stage of a multi-step operation failed (`validate`, `prepare`, `apply`,
    /// `verify`) by appending `(phase: ...)` to the message. The variant and, for I/O errors, the
    /// `ErrorKind` are kept, so callers that branch on them are unaffected. Tagging twice is a no-op.
    pub(crate) fn in_phase(self, phase: &str) -> Error {
        let tag = |m: String| {
            if m.contains("(phase: ") {
                m
            } else {
                format!("{m} (phase: {phase})")
            }
        };
        match self {
            Error::Io(e) => {
                let kind = e.kind();
                Error::Io(io::Error::new(kind, tag(e.to_string())))
            }
            Error::InvalidPatch(m) => Error::InvalidPatch(tag(m)),
            Error::Unsupported(m) => Error::Unsupported(tag(m)),
            Error::UnsafePath(m) => Error::UnsafePath(tag(m)),
            Error::SizeMismatch(m) => Error::SizeMismatch(tag(m)),
            Error::ChecksumMismatch(m) => Error::ChecksumMismatch(tag(m)),
            Error::LimitExceeded(m) => Error::LimitExceeded(tag(m)),
        }
    }
}

/// `map_err` adapter for code that speaks `io::Error` internally: tags the failure with its phase.
pub(crate) fn in_phase(phase: &'static str) -> impl FnOnce(io::Error) -> io::Error {
    move |e| Error::from(e).in_phase(phase).into()
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::InvalidPatch(m) => write!(f, "invalid patch: {m}"),
            Error::Unsupported(m) => write!(f, "unsupported: {m}"),
            Error::UnsafePath(m) => write!(f, "unsafe path in patch: {m}"),
            Error::SizeMismatch(m) => write!(f, "size mismatch: {m}"),
            Error::ChecksumMismatch(m) => write!(f, "checksum mismatch: {m}"),
            Error::LimitExceeded(m) => write!(f, "limit exceeded: {m}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        // Internal modules still speak io::Error; recover typed errors that were tunnelled through one.
        if e.get_ref().is_some_and(|inner| inner.is::<Error>()) {
            if let Some(inner) = e.into_inner()
                && let Ok(typed) = inner.downcast::<Error>()
            {
                return *typed;
            }
            return Error::InvalidPatch("lost error".into());
        }
        match e.kind() {
            io::ErrorKind::Unsupported => Error::Unsupported(e.to_string()),
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => {
                Error::InvalidPatch(e.to_string())
            }
            _ => Error::Io(e),
        }
    }
}

impl From<Error> for io::Error {
    fn from(e: Error) -> Self {
        match e {
            Error::Io(e) => e,
            other => io::Error::new(io::ErrorKind::InvalidData, other),
        }
    }
}

impl From<String> for Error {
    fn from(s: String) -> Self {
        Error::InvalidPatch(s)
    }
}
impl From<&str> for Error {
    fn from(s: &str) -> Self {
        Error::InvalidPatch(s.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_tag_keeps_the_variant_and_the_io_kind() {
        let e = Error::ChecksumMismatch("x".into()).in_phase("verify");
        assert!(matches!(&e, Error::ChecksumMismatch(m) if m == "x (phase: verify)"));
        let io_err = io::Error::new(io::ErrorKind::StorageFull, "disk full");
        match Error::Io(io_err).in_phase("apply") {
            Error::Io(e) => {
                assert_eq!(e.kind(), io::ErrorKind::StorageFull);
                assert!(e.to_string().contains("(phase: apply)"));
            }
            other => panic!("variant changed: {other}"),
        }
    }

    #[test]
    fn phase_tag_is_applied_once_and_survives_an_io_round_trip() {
        let once = in_phase("validate")(io::Error::from(Error::SizeMismatch("old".into())));
        let twice = in_phase("apply")(once);
        match Error::from(twice) {
            Error::SizeMismatch(m) => assert_eq!(m, "old (phase: validate)"),
            other => panic!("typed error lost: {other}"),
        }
    }
}
