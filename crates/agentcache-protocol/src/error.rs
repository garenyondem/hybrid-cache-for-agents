//! Error envelope types and `CacheError` to HTTP status mapping.

use agentcache_core::CacheError;
use serde::{Deserialize, Serialize};

/// Stable machine-readable error codes used on the wire.
///
/// Core `CacheError::code()` values already match these constants. The extra
/// [`ErrorCode::RATE_LIMITED`] code is used by the daemon when the lease cap is
/// reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ErrorCode;

impl ErrorCode {
    /// The request, key, namespace, tag, subject, or payload is not valid.
    pub const INVALID_INPUT: &'static str = "invalid_input";
    /// Authentication is missing or invalid.
    pub const UNAUTHORIZED: &'static str = "unauthorized";
    /// The caller is authenticated but not allowed to do this operation.
    pub const FORBIDDEN: &'static str = "forbidden";
    /// The requested resource does not exist.
    pub const NOT_FOUND: &'static str = "not_found";
    /// A load lease is missing, expired, owned by another caller, or stale.
    pub const LEASE_INVALID: &'static str = "lease_invalid";
    /// The request is valid but rejected by policy.
    pub const POLICY_VIOLATION: &'static str = "policy_violation";
    /// A value, key, or request exceeds a size limit.
    pub const TOO_LARGE: &'static str = "too_large";
    /// The daemon's lease table is full.
    pub const RATE_LIMITED: &'static str = "rate_limited";
    /// A storage quota cannot accommodate the request.
    pub const QUOTA_EXCEEDED: &'static str = "quota_exceeded";
    /// A disk, database, or I/O operation failed.
    pub const STORAGE_ERROR: &'static str = "storage_error";
    /// An unexpected internal failure occurred.
    pub const INTERNAL: &'static str = "internal";
}

/// The `error` object inside an [`ErrorEnvelope`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiErrorBody {
    /// Stable machine-readable error code.
    pub code: String,
    /// Human-readable error message.
    pub message: String,
}

/// JSON body for every non-2xx HTTP response: `{ "error": { ... } }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    /// Error details.
    pub error: ApiErrorBody,
}

impl ErrorEnvelope {
    /// Creates an envelope from a code and a message.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error: ApiErrorBody {
                code: code.into(),
                message: message.into(),
            },
        }
    }

    /// Creates an envelope by mapping a [`CacheError`] to its wire code.
    pub fn from_cache_error(error: &CacheError) -> Self {
        Self::new(error.code(), error.message())
    }

    /// Returns the wire error code.
    pub fn code(&self) -> &str {
        &self.error.code
    }

    /// Returns the human-readable message.
    pub fn message(&self) -> &str {
        &self.error.message
    }

    /// Returns the HTTP status for this envelope's code.
    pub fn status(&self) -> u16 {
        status_for_code(&self.error.code)
    }

    /// Creates an `invalid_input` envelope.
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::INVALID_INPUT, message)
    }

    /// Creates an `unauthorized` envelope.
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::UNAUTHORIZED, message)
    }

    /// Creates a `forbidden` envelope.
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::FORBIDDEN, message)
    }

    /// Creates a `not_found` envelope.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NOT_FOUND, message)
    }

    /// Creates a `lease_invalid` envelope.
    pub fn lease_invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::LEASE_INVALID, message)
    }

    /// Creates a `policy_violation` envelope.
    pub fn policy_violation(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::POLICY_VIOLATION, message)
    }

    /// Creates a `too_large` envelope.
    pub fn too_large(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::TOO_LARGE, message)
    }

    /// Creates a `rate_limited` envelope.
    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::RATE_LIMITED, message)
    }

    /// Creates a `quota_exceeded` envelope.
    pub fn quota_exceeded(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::QUOTA_EXCEEDED, message)
    }

    /// Creates a `storage_error` envelope.
    pub fn storage_error(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::STORAGE_ERROR, message)
    }

    /// Creates an `internal` envelope.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::INTERNAL, message)
    }
}

impl From<&CacheError> for ErrorEnvelope {
    fn from(error: &CacheError) -> Self {
        Self::from_cache_error(error)
    }
}

impl From<CacheError> for ErrorEnvelope {
    fn from(error: CacheError) -> Self {
        Self::from_cache_error(&error)
    }
}

/// Returns the HTTP status code for a [`CacheError`].
///
/// Mapping: `InvalidInput` 400, `Unauthorized` 401, `Forbidden` 403,
/// `NotFound` 404, `LeaseInvalid` 409, `TooLarge` 413, `PolicyViolation` 422,
/// `Storage` and `Internal` 500, `QuotaExceeded` 507.
pub fn status_for_error(error: &CacheError) -> u16 {
    match error {
        CacheError::InvalidInput(_) => 400,
        CacheError::Unauthorized(_) => 401,
        CacheError::Forbidden(_) => 403,
        CacheError::NotFound(_) => 404,
        CacheError::LeaseInvalid(_) => 409,
        CacheError::TooLarge(_) => 413,
        CacheError::PolicyViolation(_) => 422,
        CacheError::QuotaExceeded(_) => 507,
        CacheError::Storage(_) | CacheError::Internal(_) => 500,
    }
}

/// Returns the HTTP status code for a wire error code.
///
/// Unknown codes map to 500.
pub fn status_for_code(code: &str) -> u16 {
    match code {
        ErrorCode::INVALID_INPUT => 400,
        ErrorCode::UNAUTHORIZED => 401,
        ErrorCode::FORBIDDEN => 403,
        ErrorCode::NOT_FOUND => 404,
        ErrorCode::LEASE_INVALID => 409,
        ErrorCode::TOO_LARGE => 413,
        ErrorCode::POLICY_VIOLATION => 422,
        ErrorCode::RATE_LIMITED => 429,
        ErrorCode::QUOTA_EXCEEDED => 507,
        ErrorCode::STORAGE_ERROR | ErrorCode::INTERNAL => 500,
        _ => 500,
    }
}

/// Returns a fallback wire error code for an HTTP status without an envelope.
///
/// Clients use this when a server returns a non-JSON error response.
pub fn fallback_code_for_status(status: u16) -> &'static str {
    match status {
        400 => ErrorCode::INVALID_INPUT,
        401 => ErrorCode::UNAUTHORIZED,
        403 => ErrorCode::FORBIDDEN,
        404 => ErrorCode::NOT_FOUND,
        409 => ErrorCode::LEASE_INVALID,
        413 => ErrorCode::TOO_LARGE,
        422 => ErrorCode::POLICY_VIOLATION,
        429 => ErrorCode::RATE_LIMITED,
        500..=599 => ErrorCode::INTERNAL,
        300..=399 => "invalid_response",
        _ => ErrorCode::INVALID_INPUT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_error_mapping_matches_the_specification() {
        let cases = [
            (CacheError::InvalidInput("x".into()), 400, "invalid_input"),
            (CacheError::Unauthorized("x".into()), 401, "unauthorized"),
            (CacheError::Forbidden("x".into()), 403, "forbidden"),
            (CacheError::NotFound("x".into()), 404, "not_found"),
            (CacheError::LeaseInvalid("x".into()), 409, "lease_invalid"),
            (
                CacheError::PolicyViolation("x".into()),
                422,
                "policy_violation",
            ),
            (CacheError::TooLarge("x".into()), 413, "too_large"),
            (CacheError::QuotaExceeded("x".into()), 507, "quota_exceeded"),
            (CacheError::Storage("x".into()), 500, "storage_error"),
            (CacheError::Internal("x".into()), 500, "internal"),
        ];
        for (error, status, code) in cases {
            assert_eq!(status_for_error(&error), status, "{error:?}");
            assert_eq!(error.code(), code, "{error:?}");
            assert_eq!(status_for_code(code), status, "{error:?}");
            let envelope = ErrorEnvelope::from_cache_error(&error);
            assert_eq!(envelope.error.code, code);
            assert_eq!(envelope.error.message, "x");
            assert_eq!(envelope.status(), status);
        }
        assert_eq!(status_for_code("rate_limited"), 429);
        assert_eq!(status_for_code("unknown_code"), 500);
        assert_eq!(fallback_code_for_status(422), "policy_violation");
        assert_eq!(fallback_code_for_status(429), "rate_limited");
        assert_eq!(fallback_code_for_status(418), "invalid_input");
        assert_eq!(fallback_code_for_status(302), "invalid_response");
        assert_eq!(fallback_code_for_status(503), "internal");
    }

    #[test]
    fn envelope_serializes_with_error_object() {
        let envelope = ErrorEnvelope::invalid_input("bad key");
        let json = serde_json::to_value(&envelope).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"error": {"code": "invalid_input", "message": "bad key"}})
        );
        let parsed: ErrorEnvelope = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, envelope);
    }
}
