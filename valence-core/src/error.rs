//! Error types for Valence routing and backends.

use thiserror::Error;

use crate::redact::redact_credentials_in_text;

#[derive(Debug, Error)]
pub enum Error {
    #[error("Database error: {message}")]
    Database {
        message: String,
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },

    #[error("Not found: {0}")]
    NotFound(String),

    #[error("Validation error: {0}")]
    Validation(String),

    #[error("Privacy policy violation: {0}")]
    Privacy(String),

    #[error("Internal error: {0}")]
    Internal(String),

    #[error("Serialization error: {message}")]
    Serialization {
        message: String,
        #[source]
        source: Option<serde_json::Error>,
    },

    #[error("Pending deletion: {0}")]
    PendingDeletion(String),

    #[error("Identity error: {0}")]
    Identity(String),

    /// A compare-and-set write found the row changed since it was read; nothing was written.
    #[error("Conflict: {0}")]
    Conflict(String),

    /// A batch guard ([`crate::WriteOp::RequireCount`]) no longer held when the batch ran;
    /// nothing in the batch was written.
    #[error("Precondition failed: {0}")]
    PreconditionFailed(String),
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self::serialization(e)
    }
}

impl Error {
    /// Build a [`Error::Database`] with URL userinfo redacted from the message.
    #[must_use]
    pub fn database(msg: impl AsRef<str>) -> Self {
        Self::Database {
            message: redact_credentials_in_text(msg.as_ref()),
            source: None,
        }
    }

    /// Build a [`Error::Database`] with a typed source cause and redacted message.
    #[must_use]
    pub fn database_with_source(
        msg: impl AsRef<str>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::Database {
            message: redact_credentials_in_text(msg.as_ref()),
            source: Some(Box::new(source)),
        }
    }

    /// Build a [`Error::Serialization`] that preserves the `serde_json` cause.
    #[must_use]
    pub fn serialization(e: serde_json::Error) -> Self {
        Self::Serialization {
            message: e.to_string(),
            source: Some(e),
        }
    }

    /// Build a [`Error::Serialization`] from a message when no serde cause is available.
    #[must_use]
    pub fn serialization_msg(msg: impl Into<String>) -> Self {
        Self::Serialization {
            message: msg.into(),
            source: None,
        }
    }

    /// True when the database engine reported MVCC / transaction contention that may succeed on retry.
    pub fn is_retryable_transaction_contention(&self) -> bool {
        match self {
            Error::Database { message, .. } => {
                let s = message.to_lowercase();
                s.contains("read or write conflict")
                    || s.contains("can be retried")
                    || (s.contains("failed transaction") && s.contains("conflict"))
            }
            _ => false,
        }
    }

    /// Build the [`Error::Validation`] a write gets when it would duplicate a
    /// `unique: true` field value.
    ///
    /// Generated models return it from their pre-write probe, and the SQL
    /// backends return it when the database unique index rejects a racing
    /// write, so callers can match one shape with [`Error::as_unique_violation`].
    #[must_use]
    pub fn unique_violation(table: &str, field: &str) -> Self {
        Self::Validation(format!("{UNIQUE_VIOLATION_PREFIX}{table}.{field}"))
    }

    /// Build the [`Error::Validation`] a write gets when it conflicts with a row the
    /// actor cannot read.
    ///
    /// The message names no table, field or row, so it never varies with what the hidden
    /// row holds. A conflict is still visible as a failure: a unique value is global.
    /// Match it with [`Error::is_hidden_conflict`].
    #[must_use]
    pub fn conflict() -> Self {
        Self::Validation(HIDDEN_CONFLICT_MESSAGE.to_string())
    }

    /// True for the error [`Error::conflict`] builds: a `unique: true` write clashed
    /// with a row the actor cannot read.
    ///
    /// The error carries no table or field, so callers with more than one unique field
    /// can't tell which one clashed. A clash on a readable row is an
    /// [`Error::unique_violation`] instead.
    #[must_use]
    pub fn is_hidden_conflict(&self) -> bool {
        matches!(self, Error::Validation(message) if message == HIDDEN_CONFLICT_MESSAGE)
    }

    /// The `(table, field)` named by an [`Error::unique_violation`], or `None`
    /// for any other error, including [`Error::conflict`] (see
    /// [`Error::is_hidden_conflict`]).
    #[must_use]
    pub fn as_unique_violation(&self) -> Option<(&str, &str)> {
        let Error::Validation(message) = self else {
            return None;
        };
        message
            .strip_prefix(UNIQUE_VIOLATION_PREFIX)?
            .split_once('.')
    }
}

const UNIQUE_VIOLATION_PREFIX: &str = "Unique constraint violation on ";
const HIDDEN_CONFLICT_MESSAGE: &str = "Write conflicts with an existing record";

impl From<&str> for Error {
    fn from(s: &str) -> Self {
        Error::Validation(s.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_redacts_url_userinfo() {
        let err = Error::database("connect failed: postgres://user:secret@host/db");
        let s = err.to_string();
        assert!(s.contains("postgres://***@host/db"));
        assert!(!s.contains("secret"));
    }

    #[test]
    fn serialization_preserves_source() {
        let raw = serde_json::from_str::<u32>("not-json").expect_err("bad json");
        let err = Error::from(raw);
        let Error::Serialization {
            source: Some(_), ..
        } = err
        else {
            panic!("expected Serialization with source: {err:?}");
        };
    }

    #[test]
    fn error_unique_violation_round_trips_happy() {
        let err = Error::unique_violation("tag", "name_key");
        assert_eq!(err.as_unique_violation(), Some(("tag", "name_key")));
        assert_eq!(
            err.to_string(),
            "Validation error: Unique constraint violation on tag.name_key"
        );
    }

    #[test]
    fn as_unique_violation_ignores_other_validation_sad() {
        assert_eq!(
            Error::Validation("name is required".into()).as_unique_violation(),
            None
        );
        assert_eq!(
            Error::database("Unique constraint violation on tag.name_key").as_unique_violation(),
            None
        );
    }

    #[test]
    fn conflict_is_hidden_conflict_happy() {
        let err = Error::conflict();
        assert!(err.is_hidden_conflict());
        assert_eq!(err.as_unique_violation(), None);
        assert_eq!(
            err.to_string(),
            "Validation error: Write conflicts with an existing record"
        );
    }

    #[test]
    fn is_hidden_conflict_ignores_other_errors_sad() {
        assert!(!Error::unique_violation("tag", "name_key").is_hidden_conflict());
        assert!(!Error::Validation("name is required".into()).is_hidden_conflict());
        assert!(
            !Error::Conflict("Write conflicts with an existing record".into()).is_hidden_conflict()
        );
    }

    #[test]
    fn unique_violation_not_retried() {
        assert!(!Error::unique_violation("tag", "name_key").is_retryable_transaction_contention());
    }
}
