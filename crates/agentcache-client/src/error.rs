//! Client error type.

use std::fmt;

use agentcache_protocol::ErrorEnvelope;

/// Error returned by [`CacheClient`](crate::CacheClient) operations.
///
/// Server-side failures keep the daemon's wire `code` and HTTP `status`.
/// Client-side failures use one of [`ClientError::CONNECTION_ERROR`],
/// [`ClientError::INVALID_RESPONSE`], or [`ClientError::INVALID_INPUT`].
/// Error messages never contain the bearer token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientError {
    /// Machine-readable error code.
    pub code: String,
    /// Human-readable message.
    pub message: String,
    /// HTTP status code when the error came from an HTTP response.
    pub status: Option<u16>,
}

impl ClientError {
    /// Code for network, connection, and timeout failures.
    pub const CONNECTION_ERROR: &'static str = "connection_error";
    /// Code for malformed or unexpected HTTP responses.
    pub const INVALID_RESPONSE: &'static str = "invalid_response";
    /// Code for invalid client input or configuration.
    pub const INVALID_INPUT: &'static str = "invalid_input";

    /// Creates an error without an HTTP status.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            status: None,
        }
    }

    /// Creates an error with an HTTP status.
    pub fn with_status(code: impl Into<String>, message: impl Into<String>, status: u16) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            status: Some(status),
        }
    }

    /// Creates a `connection_error`.
    pub fn connection_error(message: impl Into<String>) -> Self {
        Self::new(Self::CONNECTION_ERROR, message)
    }

    /// Creates an `invalid_response` error.
    pub fn invalid_response(message: impl Into<String>) -> Self {
        Self::new(Self::INVALID_RESPONSE, message)
    }

    /// Creates an `invalid_input` error.
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(Self::INVALID_INPUT, message)
    }

    /// Creates an error from a daemon [`ErrorEnvelope`], passing the code through.
    pub fn from_envelope(status: u16, envelope: &ErrorEnvelope) -> Self {
        let message = if envelope.error.message.is_empty() {
            format!("HTTP {status} error")
        } else {
            envelope.error.message.clone()
        };
        Self::with_status(envelope.error.code.clone(), message, status)
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            Some(status) => write!(f, "{} (HTTP {status}): {}", self.code, self.message),
            None => write!(f, "{}: {}", self.code, self.message),
        }
    }
}

impl std::error::Error for ClientError {}

#[cfg(test)]
mod tests {
    use super::*;
    use agentcache_protocol::ErrorCode;

    #[test]
    fn display_includes_code_message_and_optional_status() {
        let plain = ClientError::connection_error("refused");
        assert_eq!(plain.code, "connection_error");
        assert_eq!(plain.status, None);
        assert_eq!(plain.to_string(), "connection_error: refused");

        let server = ClientError::with_status(ErrorCode::LEASE_INVALID, "stale lease", 409);
        assert_eq!(server.to_string(), "lease_invalid (HTTP 409): stale lease");
    }

    #[test]
    fn envelope_conversion_passes_code_through() {
        let envelope = ErrorEnvelope::forbidden("not admin");
        let error = ClientError::from_envelope(403, &envelope);
        assert_eq!(error.code, "forbidden");
        assert_eq!(error.message, "not admin");
        assert_eq!(error.status, Some(403));

        let empty = ErrorEnvelope::new("internal", "");
        let error = ClientError::from_envelope(500, &empty);
        assert_eq!(error.message, "HTTP 500 error");
    }
}
