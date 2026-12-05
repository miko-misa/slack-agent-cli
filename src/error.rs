//! The one error type. Exit codes and JSON `code` values come from here.

use crate::render::Message;
use crate::target::Candidate;

#[derive(Debug)]
pub enum Error {
    /// Wrong arguments. Nothing was sent.
    Usage(String),
    /// No usable token, or a token that does not belong to the target.
    Auth(String),
    /// A name, handle or URL that does not identify exactly one target.
    Target(String, Vec<Candidate>),
    /// The message is not what the handle's reader saw. Nothing was changed.
    Conflict(String, Option<Box<Message>>),
    /// Slack refused before doing anything.
    Slack { error: String, detail: String },
    /// The request never reached Slack, or a read failed.
    Network(String),
    /// A write may or may not have happened.
    Unknown(String),
    /// Local files.
    Local(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn code(&self) -> &str {
        match self {
            Error::Usage(_) => "usage",
            Error::Auth(_) => "auth",
            Error::Target(..) => "target",
            Error::Conflict(..) => "changed",
            Error::Slack { error, .. } => error,
            Error::Network(_) => "network",
            Error::Unknown(_) => "unknown",
            Error::Local(_) => "local",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Error::Usage(m) | Error::Auth(m) | Error::Target(m, _) | Error::Conflict(m, _) => m,
            Error::Network(m) | Error::Unknown(m) | Error::Local(m) => m,
            Error::Slack { detail, .. } => detail,
        }
    }

    /// True when nothing changed in Slack.
    pub fn unchanged(&self) -> bool {
        !matches!(self, Error::Unknown(_))
    }

    pub fn exit(&self) -> u8 {
        match self {
            Error::Usage(_) => 2,
            Error::Unknown(_) => 3,
            _ => 1,
        }
    }
}
