use nanocode_durability_core::StoreError;
use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogQueryError {
    Store(StoreError),
    Rejected(String),
    InvalidSetup(String),
    Policy(String),
    Decode(String),
}

impl fmt::Display for LogQueryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => write!(formatter, "log query store error: {error}"),
            Self::Rejected(reason) => write!(formatter, "log query rejected: {reason}"),
            Self::InvalidSetup(reason) => write!(formatter, "invalid session setup: {reason}"),
            Self::Policy(reason) => write!(formatter, "read policy error: {reason}"),
            Self::Decode(reason) => write!(formatter, "turn log decode error: {reason}"),
        }
    }
}

impl std::error::Error for LogQueryError {}

impl From<StoreError> for LogQueryError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}
