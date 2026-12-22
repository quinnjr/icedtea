//! The registry's error vocabulary, shared by the daemon and the client so a
//! consumer can match on a failure instead of parsing a string.

use crate::value::Tag;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryError {
    /// The path did not match the grammar ([`crate::path::validate_path`]).
    InvalidPath(String),
    /// A write to a registered key carried the wrong tag.
    TypeMismatch {
        path: String,
        expected: Tag,
        got: Tag,
    },
    /// `Get` on an absent, unregistered key.
    NotFound(String),
    /// A value outside its spec's `choices`/`range`.
    OutOfRange { path: String, reason: String },
    /// A resource cap was exceeded (depth, size, count, list length).
    LimitExceeded(String),
    /// Two specs declared one path, or a spec was internally inconsistent —
    /// always a build defect, never a runtime input error.
    Schema(String),
    /// What is stored at a path is no value. It is there, so it is not for a
    /// writer to replace unasked; unsetting it clears it.
    Corrupt { path: String, reason: String },
    /// The registry was changed since the commit that a [`crate::store::Batch`] builds
    /// on. Nothing was written; look again, and decide anew.
    Stale,
    /// The backing store failed (open, read, write).
    Storage(String),
    /// The daemon is not reachable.
    Unavailable(String),
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegistryError::InvalidPath(msg) => write!(f, "invalid path: {msg}"),
            RegistryError::TypeMismatch {
                path,
                expected,
                got,
            } => write!(
                f,
                "type mismatch at {path}: expected {}, got {}",
                expected.name(),
                got.name()
            ),
            RegistryError::NotFound(path) => write!(f, "no value at {path}"),
            RegistryError::OutOfRange { path, reason } => {
                write!(f, "value rejected at {path}: {reason}")
            }
            RegistryError::LimitExceeded(msg) => write!(f, "limit exceeded: {msg}"),
            RegistryError::Schema(msg) => write!(f, "schema error: {msg}"),
            RegistryError::Corrupt { path, reason } => write!(f, "{CORRUPT}{path}: {reason}"),
            RegistryError::Stale => write!(f, "{STALE}"),
            RegistryError::Storage(msg) => write!(f, "storage error: {msg}"),
            RegistryError::Unavailable(msg) => write!(f, "registry unavailable: {msg}"),
        }
    }
}

impl std::error::Error for RegistryError {}

/// What the message of [`RegistryError::Corrupt`] starts with.
const CORRUPT: &str = "unreadable value at ";

/// The message of [`RegistryError::Stale`].
const STALE: &str = "the registry was changed meanwhile";

impl RegistryError {
    /// The [`RegistryError::Corrupt`] or [`RegistryError::Stale`] that says `msg`, which
    /// is all the bus has of it.
    pub(crate) fn from_message(msg: &str) -> Option<Self> {
        if msg == STALE {
            return Some(RegistryError::Stale);
        }
        let (path, reason) = match msg.strip_prefix(CORRUPT) {
            Some(what) => what.split_once(": ")?,
            // So says a daemon that still runs from before an upgrade.
            None => msg
                .strip_prefix("storage error: stored value at ")?
                .split_once(" is corrupt: ")?,
        };
        Some(RegistryError::Corrupt {
            path: path.into(),
            reason: reason.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_name_the_failure() {
        assert_eq!(
            RegistryError::NotFound("/a".into()).to_string(),
            "no value at /a"
        );
        assert_eq!(
            RegistryError::TypeMismatch {
                path: "/a".into(),
                expected: Tag::Uint,
                got: Tag::Str,
            }
            .to_string(),
            "type mismatch at /a: expected uint, got str"
        );
    }

    /// Mutation check: change what the message starts with in one of the two.
    #[test]
    fn what_a_caller_acts_on_is_told_from_other_failures_by_its_message() {
        let corrupt = RegistryError::Corrupt {
            path: "/apps/a".into(),
            reason: "bad: worse".into(),
        };
        for err in [corrupt, RegistryError::Stale] {
            let back = RegistryError::from_message(&err.to_string());
            assert_eq!(back, Some(err));
        }
        let old = "storage error: stored value at /apps/a is corrupt: bad: worse";
        let Some(RegistryError::Corrupt { path, reason }) = RegistryError::from_message(old) else {
            panic!("{old}");
        };
        assert_eq!((path.as_str(), reason.as_str()), ("/apps/a", "bad: worse"));
        let other = RegistryError::Storage("disk".into()).to_string();
        assert_eq!(RegistryError::from_message(&other), None);
    }
}
