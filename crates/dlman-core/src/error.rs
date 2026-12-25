//! Error types for DLMan core

use thiserror::Error;
use uuid::Uuid;

/// Errors that can occur in DLMan core
#[derive(Debug, Error)]
pub enum DlmanError {
    #[error("Network error: {0}")]
    Network(#[from] reqwest::Error),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Download not found: {0}")]
    NotFound(Uuid),

    #[error("Invalid URL: {0}")]
    InvalidUrl(String),

    #[error("Resume not supported for this download")]
    ResumeNotSupported,

    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("Download was cancelled")]
    Cancelled,

    #[error("Download was paused")]
    Paused,

    #[error("Invalid operation: {0}")]
    InvalidOperation(String),

    #[error("Serialization error: {0}")]
    Serialization(String),

    #[error("Download already exists: {0}")]
    AlreadyExists(Uuid),

    #[error("Server error: {status} - {message}")]
    ServerError { status: u16, message: String },

    #[error("Authentication required for {domain} (HTTP {status})")]
    AuthenticationRequired { domain: String, url: String, status: u16 },

    #[error("Timeout")]
    Timeout,

    #[error("Server truncated the requested segment.")]
    IncompleteTransfer,

    /// A 200 answer where part of the file was requested.
    #[error("Server ignored a segmented range; partial data was preserved.")]
    RangeIgnored,

    /// The server asked us to slow down (HTTP 429) or is temporarily
    /// unavailable (HTTP 503). `retry_after` is its hint, in seconds.
    #[error("Server is busy or rate-limiting downloads (HTTP {status})")]
    Throttled { status: u16, retry_after: Option<u64> },

    #[error("Unknown error: {0}")]
    Unknown(String),
}

impl DlmanError {
    /// Check if this error is retryable
    pub fn is_retryable(&self) -> bool {
        match self {
            DlmanError::Network(_)
            | DlmanError::Timeout
            | DlmanError::IncompleteTransfer
            | DlmanError::Throttled { .. } => true,
            // 408 Request Timeout, 425 Too Early and 429 Too Many Requests are
            // transient by definition; every 5xx may clear on its own.
            DlmanError::ServerError { status, .. } => {
                matches!(*status, 408 | 425 | 429) || *status >= 500
            }
            // Retrying with the same (missing) credentials cannot succeed. Fail
            // fast so the user sees the credential prompt immediately; the job
            // resumes from its saved progress once credentials are supplied.
            DlmanError::AuthenticationRequired { .. } => false,
            _ => false,
        }
    }

    /// Whether this may be the answer to one request too many, or that of a single
    /// node, rather than a verdict on the file. Applies to requests that were not
    /// accepted; hosts are inventive in how they refuse those.
    pub(crate) fn may_concern_one_request(&self) -> bool {
        match self {
            DlmanError::AuthenticationRequired { status, .. } => *status != 401,
            DlmanError::ServerError { .. } | DlmanError::RangeIgnored | DlmanError::InvalidOperation(_) => true,
            _ => self.is_retryable(),
        }
    }

    pub(crate) fn is_denial(&self) -> bool {
        matches!(self, DlmanError::AuthenticationRequired { status: 403, .. })
    }

    /// Server-provided delay before the next attempt, if any.
    pub fn retry_after(&self) -> Option<std::time::Duration> {
        match self {
            DlmanError::Throttled { retry_after: Some(seconds), .. } => {
                Some(std::time::Duration::from_secs(*seconds))
            }
            _ => None,
        }
    }
}

// Allow converting to String for Tauri commands
impl From<DlmanError> for String {
    fn from(error: DlmanError) -> Self {
        error.to_string()
    }
}
