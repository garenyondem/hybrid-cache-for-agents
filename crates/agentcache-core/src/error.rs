//! Error type shared by the core library, the disk tier, and the protocol layer.

use std::fmt;

/// All errors produced by AgentCache.
///
/// [`CacheError::code`] returns the stable machine-readable wire code for an
/// error. Core cache operations return [`CacheError::InvalidInput`],
/// [`CacheError::PolicyViolation`], [`CacheError::TooLarge`],
/// [`CacheError::QuotaExceeded`], [`CacheError::Storage`], and
/// [`CacheError::Internal`]. The remaining variants exist so that API layers
/// can map authentication and authorisation failures onto the same type and
/// error-code vocabulary.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CacheError {
    /// A request, key, namespace, tag, subject, or serialized payload is not valid.
    InvalidInput(String),
    /// A request is syntactically valid but rejected by policy.
    PolicyViolation(String),
    /// A value, key, or request exceeds a size limit.
    TooLarge(String),
    /// A storage quota cannot accommodate the request.
    QuotaExceeded(String),
    /// A disk, database, or I/O operation failed.
    Storage(String),
    /// An unexpected internal failure occurred.
    Internal(String),
    /// Authentication is missing or invalid. Not produced by core cache operations.
    Unauthorized(String),
    /// The caller is authenticated but not allowed to perform the operation.
    Forbidden(String),
    /// A requested resource does not exist.
    NotFound(String),
    /// A load lease is missing, expired, owned by another caller, or stale.
    LeaseInvalid(String),
}

impl CacheError {
    /// Returns the stable wire error code for this error.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "invalid_input",
            Self::PolicyViolation(_) => "policy_violation",
            Self::TooLarge(_) => "too_large",
            Self::QuotaExceeded(_) => "quota_exceeded",
            Self::Storage(_) => "storage_error",
            Self::Internal(_) => "internal",
            Self::Unauthorized(_) => "unauthorized",
            Self::Forbidden(_) => "forbidden",
            Self::NotFound(_) => "not_found",
            Self::LeaseInvalid(_) => "lease_invalid",
        }
    }

    /// Returns the human-readable message without the error code prefix.
    pub fn message(&self) -> &str {
        match self {
            Self::InvalidInput(message)
            | Self::PolicyViolation(message)
            | Self::TooLarge(message)
            | Self::QuotaExceeded(message)
            | Self::Storage(message)
            | Self::Internal(message)
            | Self::Unauthorized(message)
            | Self::Forbidden(message)
            | Self::NotFound(message)
            | Self::LeaseInvalid(message) => message,
        }
    }

    /// Returns true when this error represents a storage-layer failure.
    ///
    /// Both [`CacheError::Storage`] and [`CacheError::QuotaExceeded`] are
    /// produced by disk operations.
    pub fn is_storage(&self) -> bool {
        matches!(self, Self::Storage(_) | Self::QuotaExceeded(_))
    }

    /// Creates an [`CacheError::InvalidInput`] error.
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::InvalidInput(message.into())
    }

    /// Creates a [`CacheError::Storage`] error.
    pub fn storage(message: impl Into<String>) -> Self {
        Self::Storage(message.into())
    }
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code(), self.message())
    }
}

impl std::error::Error for CacheError {}

impl From<serde_json::Error> for CacheError {
    fn from(error: serde_json::Error) -> Self {
        Self::InvalidInput(error.to_string())
    }
}

impl From<std::io::Error> for CacheError {
    fn from(error: std::io::Error) -> Self {
        Self::Storage(error.to_string())
    }
}
