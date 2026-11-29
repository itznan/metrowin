use crate::redact::redact_sensitive_text;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Canonical backend failure categories preserved across crate boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    InvalidInput,
    AuthExpired,
    Unavailable,
    RateLimited,
    Transport,
    Decode,
    Storage,
    Cancelled,
    Unsupported,
}

/// Typed backend error preserving failure cause and retry semantics.
#[derive(Debug, Error)]
pub enum MetroError {
    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("authentication required or expired: {0}")]
    AuthExpired(String),

    #[error("media or resource unavailable: {0}")]
    Unavailable(String),

    #[error("rate limited (retry_after_secs={retry_after_secs:?}): {message}")]
    RateLimited {
        retry_after_secs: Option<u64>,
        message: String,
    },

    #[error("transport error: {message}")]
    Transport { message: String, retryable: bool },

    #[error("decode failure: {0}")]
    Decode(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("operation cancelled")]
    Cancelled,

    #[error("unsupported operation: {0}")]
    Unsupported(String),
}

impl MetroError {
    pub fn transport(message: impl AsRef<str>, retryable: bool) -> Self {
        Self::Transport {
            message: redact_sensitive_text(message.as_ref()),
            retryable,
        }
    }

    pub fn rate_limited(retry_after_secs: Option<u64>, message: impl AsRef<str>) -> Self {
        Self::RateLimited {
            retry_after_secs,
            message: redact_sensitive_text(message.as_ref()),
        }
    }

    pub fn auth_expired(message: impl AsRef<str>) -> Self {
        Self::AuthExpired(redact_sensitive_text(message.as_ref()))
    }

    pub fn category(&self) -> ErrorCategory {
        match self {
            Self::InvalidInput(_) => ErrorCategory::InvalidInput,
            Self::AuthExpired(_) => ErrorCategory::AuthExpired,
            Self::Unavailable(_) => ErrorCategory::Unavailable,
            Self::RateLimited { .. } => ErrorCategory::RateLimited,
            Self::Transport { .. } => ErrorCategory::Transport,
            Self::Decode(_) => ErrorCategory::Decode,
            Self::Storage(_) => ErrorCategory::Storage,
            Self::Cancelled => ErrorCategory::Cancelled,
            Self::Unsupported(_) => ErrorCategory::Unsupported,
        }
    }

    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. }
                | Self::Transport {
                    retryable: true,
                    ..
                }
        )
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

pub type MetroResult<T> = Result<T, MetroError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_distinct_error_categories_and_retryability() {
        let auth = MetroError::auth_expired("Cookie SAPISID=secret-123 expired");
        assert_eq!(auth.category(), ErrorCategory::AuthExpired);
        assert!(!auth.is_retryable());
        assert!(!auth.to_string().contains("secret-123"));

        let transient = MetroError::transport(
            "GET https://music.youtube.com/player?pot=super-secret-token failed",
            true,
        );
        assert_eq!(transient.category(), ErrorCategory::Transport);
        assert!(transient.is_retryable());
        assert!(!transient.to_string().contains("super-secret-token"));
        assert!(transient.to_string().contains("[REDACTED]"));

        let limited = MetroError::rate_limited(Some(30), "429 Too Many Requests");
        assert_eq!(limited.category(), ErrorCategory::RateLimited);
        assert!(limited.is_retryable());

        let cancelled = MetroError::Cancelled;
        assert_eq!(cancelled.category(), ErrorCategory::Cancelled);
        assert!(cancelled.is_cancelled());
        assert!(!cancelled.is_retryable());
    }
}
