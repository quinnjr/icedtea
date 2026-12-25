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
    /// Whether the same may work later, without anything being done about it but by others.
    #[must_use]
    pub fn is_passing(&self) -> bool {
        matches!(
            self,
            RegistryError::Stale | RegistryError::Storage(_) | RegistryError::Unavailable(_)
        )
    }

    /// The one that says `msg`, which is all the bus has of it.
    pub(crate) fn from_message(msg: &str) -> Option<Self> {
        if msg == STALE {
            return Some(RegistryError::Stale);
        }
        let corrupt = msg.strip_prefix(CORRUPT).and_then(|at| at.split_once(": "));
        // So says a daemon that still runs from before an upgrade.
        let old = msg.strip_prefix("storage error: stored value at ");
        let old = old.and_then(|at| at.split_once(" is corrupt: "));
        if let Some((path, reason)) = corrupt.or(old) {
            return Some(RegistryError::Corrupt {
                path: path.into(),
                reason: reason.into(),
            });
        }
        if let Some(at) = msg.strip_prefix("value rejected at ") {
            let (path, reason) = at.split_once(": ")?;
            return Some(RegistryError::OutOfRange {
                path: path.into(),
                reason: reason.into(),
            });
        }
        if let Some(at) = msg.strip_prefix("type mismatch at ") {
            let (path, tags) = at.split_once(": expected ")?;
            let (expected, got) = tags.split_once(", got ")?;
            return Some(RegistryError::TypeMismatch {
                path: path.into(),
                expected: Tag::from_name(expected)?,
                got: Tag::from_name(got)?,
            });
        }
        type Kind = fn(String) -> RegistryError;
        let kinds: [(&str, Kind); 6] = [
            ("invalid path: ", RegistryError::InvalidPath),
            ("no value at ", RegistryError::NotFound),
            ("limit exceeded: ", RegistryError::LimitExceeded),
            ("schema error: ", RegistryError::Schema),
            ("storage error: ", RegistryError::Storage),
            ("registry unavailable: ", RegistryError::Unavailable),
        ];
        let of = |(starts, kind): (&str, Kind)| {
            msg.strip_prefix(starts).map(|rest| kind(rest.to_string()))
        };
        kinds.into_iter().find_map(of)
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
    fn every_failure_is_told_from_the_others_by_its_message() {
        let (path, reason) = ("/apps/a".to_string(), "bad: worse".to_string());
        for (err, is_passing) in [
            (RegistryError::InvalidPath(reason.clone()), false),
            (
                RegistryError::TypeMismatch {
                    path: path.clone(),
                    expected: Tag::RecordList,
                    got: Tag::Str,
                },
                false,
            ),
            (RegistryError::NotFound(path.clone()), false),
            (
                RegistryError::OutOfRange {
                    path: path.clone(),
                    reason: reason.clone(),
                },
                false,
            ),
            (RegistryError::LimitExceeded(reason.clone()), false),
            (RegistryError::Schema(reason.clone()), false),
            (
                RegistryError::Corrupt {
                    path,
                    reason: reason.clone(),
                },
                false,
            ),
            (RegistryError::Stale, true),
            (RegistryError::Storage(reason.clone()), true),
            (RegistryError::Unavailable(reason), true),
        ] {
            assert_eq!(err.is_passing(), is_passing, "{err}");
            let back = RegistryError::from_message(&err.to_string());
            assert_eq!(back, Some(err));
        }
        let old = "storage error: stored value at /apps/a is corrupt: bad: worse";
        let Some(RegistryError::Corrupt { path, reason }) = RegistryError::from_message(old) else {
            panic!("{old}");
        };
        assert_eq!((path.as_str(), reason.as_str()), ("/apps/a", "bad: worse"));
        assert_eq!(RegistryError::from_message("something else"), None);
    }
}
