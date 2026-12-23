//! Bearer-token authentication and namespace scope checks.
//!
//! Tokens are compared through their SHA-256 digests with a constant-time
//! byte comparison. Raw tokens are never stored in runtime state and are never
//! logged.

use std::fmt;

use agentcache_core::namespace_matches_scope;
use axum::http::{header, HeaderMap};
use sha2::{Digest, Sha256};

use crate::config::ConfiguredPrincipal;

/// An authenticated principal in runtime form.
#[derive(Clone)]
pub(crate) struct Principal {
    pub name: String,
    pub token_digest: [u8; 32],
    pub namespaces: Vec<String>,
    pub admin: bool,
}

impl fmt::Debug for Principal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Principal")
            .field("name", &self.name)
            .field("token_digest", &"<redacted>")
            .field("namespaces", &self.namespaces)
            .field("admin", &self.admin)
            .finish()
    }
}

impl Principal {
    pub fn from_config(config: &ConfiguredPrincipal) -> Self {
        Self {
            name: config.name.clone(),
            token_digest: token_digest(&config.token),
            namespaces: config.namespaces.clone(),
            admin: config.admin,
        }
    }
}

/// Returns the SHA-256 digest of a bearer token.
pub(crate) fn token_digest(token: &str) -> [u8; 32] {
    let digest = Sha256::digest(token.as_bytes());
    let mut output = [0u8; 32];
    output.copy_from_slice(&digest);
    output
}

/// Compares two byte strings without an early exit on the first difference.
pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left_byte, right_byte) in left.iter().zip(right.iter()) {
        difference |= left_byte ^ right_byte;
    }
    std::hint::black_box(difference) == 0
}

/// Finds the principal whose token matches `token`.
///
/// Every principal is compared so that timing does not reveal which entry
/// matched. Returns `None` when the token is unknown.
pub(crate) fn find_principal<'a>(
    principals: &'a [Principal],
    token: &str,
) -> Option<&'a Principal> {
    let digest = token_digest(token);
    let mut matched: Option<&'a Principal> = None;
    for principal in principals {
        if constant_time_eq(&digest, &principal.token_digest) {
            matched = Some(principal);
        }
    }
    matched
}

/// Returns true when `principal` may access `namespace`.
pub(crate) fn namespace_allowed(principal: &Principal, namespace: &str) -> bool {
    principal.admin
        || principal
            .namespaces
            .iter()
            .any(|scope| namespace_matches_scope(namespace, scope))
}

/// Extracts the bearer token from an `Authorization` header.
///
/// Missing headers, other schemes, empty tokens, and tokens containing
/// whitespace or control characters return `None`.
pub(crate) fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let mut parts = value.splitn(2, |character: char| character.is_whitespace());
    let scheme = parts.next()?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = parts.next()?.trim();
    if token.is_empty()
        || token
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return None;
    }
    Some(token.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn principal(name: &str, token: &str, scopes: &[&str], admin: bool) -> Principal {
        let config = ConfiguredPrincipal {
            name: name.to_string(),
            token: token.to_string(),
            namespaces: scopes.iter().map(|scope| (*scope).to_string()).collect(),
            admin,
        };
        Principal::from_config(&config)
    }

    fn headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(value).expect("valid header value"),
        );
        headers
    }

    #[test]
    fn token_digest_is_32_bytes_and_distinguishes_tokens() {
        let first = token_digest("token-a");
        let second = token_digest("token-b");
        assert_eq!(first.len(), 32);
        assert_eq!(first, token_digest("token-a"));
        assert_ne!(first, second);
        // The digest is a hash, never the raw token bytes.
        assert_ne!(&first[..7], b"token-a");
        assert_eq!(
            hex::encode(token_digest("")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn constant_time_eq_matches_only_equal_inputs() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"abcdef", b"abcdef"));
        assert!(constant_time_eq(&[0u8; 32], &[0u8; 32]));
        assert!(!constant_time_eq(b"abcdef", b"abcdeg"));
        assert!(!constant_time_eq(b"abcdef", b"abcde"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(!constant_time_eq(&[0u8; 32], &[1u8; 32]));

        let first = token_digest("correct horse battery staple");
        let second = token_digest("correct horse battery stapl3");
        assert!(constant_time_eq(&first, &first));
        assert!(!constant_time_eq(&first, &second));
    }

    #[test]
    fn bearer_header_parsing_accepts_bearer_and_rejects_everything_else() {
        assert_eq!(
            bearer_token(&headers("Bearer abc123")),
            Some("abc123".to_string())
        );
        assert_eq!(
            bearer_token(&headers("bearer abc123")),
            Some("abc123".to_string())
        );
        assert_eq!(
            bearer_token(&headers("BEARER    abc123")),
            Some("abc123".to_string())
        );
        assert_eq!(
            bearer_token(&headers("Bearer\tabc123")),
            Some("abc123".to_string())
        );
        assert_eq!(
            bearer_token(&headers("Bearer abc123 ")),
            Some("abc123".to_string())
        );

        for bad in [
            "",
            "Bearer",
            "Bearer ",
            "Bearer    ",
            "Basic dXNlcjpwYXNz",
            "Bearer abc def",
            "Bearerabc",
            " Bearer abc",
            "Token abc",
            "abc",
        ] {
            assert_eq!(bearer_token(&headers(bad)), None, "header {bad:?}");
        }
        assert_eq!(bearer_token(&HeaderMap::new()), None);

        let mut duplicate = HeaderMap::new();
        duplicate.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer first"),
        );
        assert_eq!(bearer_token(&duplicate), Some("first".to_string()));
    }

    #[test]
    fn find_principal_matches_only_the_exact_token() {
        let principals = vec![
            principal("alice", "alice-token", &["tenant:acme/*"], false),
            principal("bob", "bob-token", &["*"], false),
            principal("root", "root-token", &["*"], true),
        ];
        assert_eq!(
            find_principal(&principals, "alice-token").map(|p| p.name.as_str()),
            Some("alice")
        );
        assert_eq!(
            find_principal(&principals, "bob-token").map(|p| p.name.as_str()),
            Some("bob")
        );
        assert_eq!(
            find_principal(&principals, "root-token").map(|p| p.name.as_str()),
            Some("root")
        );
        for wrong in [
            "",
            "alice-toke",
            "alice-token ",
            "Alice-token",
            "unknown",
            "alice-token\0",
        ] {
            assert!(
                find_principal(&principals, wrong).is_none(),
                "token {wrong:?}"
            );
        }
        assert!(find_principal(&[], "anything").is_none());

        let alice = find_principal(&principals, "alice-token").unwrap();
        assert_eq!(alice.token_digest, token_digest("alice-token"));
    }

    #[test]
    fn namespace_scopes_follow_core_matching_rules() {
        let alice = principal("alice", "tok-a", &["tenant:acme/*", "shared"], false);
        let bob = principal("bob", "tok-b", &["tenant:globex/*"], false);
        let root = principal("root", "tok-r", &["tenant:other"], true);

        assert!(namespace_allowed(&alice, "tenant:acme/app"));
        assert!(namespace_allowed(&alice, "tenant:acme/deep/sub.ns"));
        assert!(namespace_allowed(&alice, "shared"));
        assert!(!namespace_allowed(&alice, "tenant:acme"));
        assert!(!namespace_allowed(&alice, "tenant:acmex/app"));
        assert!(!namespace_allowed(&alice, "tenant:globex/app"));
        assert!(!namespace_allowed(&alice, "shared/child"));

        assert!(namespace_allowed(&bob, "tenant:globex/worker"));
        assert!(!namespace_allowed(&bob, "tenant:globex"));
        assert!(!namespace_allowed(&bob, "tenant:acme/app"));
        assert!(!namespace_allowed(&bob, "anything"));

        // Admin bypasses every namespace scope.
        assert!(namespace_allowed(&root, "tenant:acme/app"));
        assert!(namespace_allowed(&root, "anything"));
        assert!(namespace_allowed(&root, ""));
    }

    #[test]
    fn principal_from_config_stores_only_the_digest() {
        let source = ConfiguredPrincipal {
            name: "alice".to_string(),
            token: "plain-token".to_string(),
            namespaces: vec!["*".to_string()],
            admin: false,
        };
        let principal = Principal::from_config(&source);
        assert_eq!(principal.name, "alice");
        assert!(!principal.admin);
        assert_eq!(principal.namespaces, vec!["*"]);
        assert_eq!(principal.token_digest, token_digest("plain-token"));
        let debug = format!("{principal:?}");
        assert!(!debug.contains("plain-token"));
    }
}
