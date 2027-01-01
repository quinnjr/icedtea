//! What `OpenWith` takes, and how it answers.

use std::time::Duration;

/// How many addresses one call may have.
pub const OPEN_WITH_MOST: usize = 100;

/// How many bytes they may have in all.
pub const OPEN_WITH_MOST_BYTES: usize = 64 * 1024;

/// How many of them, for a program that takes one file at a time: it is started for each.
pub const OPEN_WITH_MOST_STARTS: usize = 10;

/// How long a call is good for. The user has clicked again after that.
pub const OPEN_WITH_LASTS: Duration = Duration::from_secs(5);

/// How a call of `OpenWith` has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum OpenOutcome {
    /// The program was started, with all of them.
    Started = 0,
    /// There is none with this id, or it is not for this desktop.
    NoProgram = 1,
    /// It takes no files, or not such: one that wants paths has none of a file elsewhere.
    TakesNoFiles = 2,
    /// One of the addresses cannot be had by a program, or they are too many. Nothing was started.
    Refused = 3,
    /// The system could not start it, or not for all of them.
    Failed = 4,
    /// The call came too late. Nothing was started.
    Late = 5,
}

impl OpenOutcome {
    #[must_use]
    pub fn from_wire(outcome: u8) -> Option<Self> {
        [
            Self::Started,
            Self::NoProgram,
            Self::TakesNoFiles,
            Self::Refused,
            Self::Failed,
            Self::Late,
        ]
        .into_iter()
        .find(|known| *known as u8 == outcome)
    }
}
