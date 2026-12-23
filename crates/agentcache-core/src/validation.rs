//! Validation and normalisation of identifiers, namespaces, tags, subjects,
//! content types, and namespace scope patterns.

use std::collections::HashSet;

use crate::error::CacheError;

/// Maximum namespace length in UTF-8 bytes.
pub const MAX_NAMESPACE_BYTES: usize = 128;
/// Maximum tag length in UTF-8 bytes.
pub const MAX_TAG_BYTES: usize = 128;
/// Maximum subject length in UTF-8 bytes.
pub const MAX_SUBJECT_BYTES: usize = 128;
/// Maximum canonical-key schema length in bytes.
pub const MAX_SCHEMA_BYTES: usize = 128;
/// Maximum `content_type` length in UTF-8 bytes.
pub const MAX_CONTENT_TYPE_BYTES: usize = 256;

/// Returns true when `byte` is one of `A-Z a-z 0-9 . _ : / -`.
fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'/' | b'-')
}

/// Validates a concrete namespace.
///
/// A namespace must be 1..=128 UTF-8 bytes, start with an ASCII alphanumeric
/// character, contain only `A-Z a-z 0-9 . _ : / -`, contain no `..`, and not
/// end with `/`.
pub fn validate_namespace(namespace: &str) -> Result<(), CacheError> {
    let bytes = namespace.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_NAMESPACE_BYTES {
        return Err(CacheError::invalid_input(format!(
            "namespace must be 1..={MAX_NAMESPACE_BYTES} UTF-8 bytes"
        )));
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(CacheError::invalid_input(
            "namespace must start with an ASCII alphanumeric character",
        ));
    }
    if bytes.ends_with(b"/") {
        return Err(CacheError::invalid_input("namespace must not end with '/'"));
    }
    if bytes.windows(2).any(|window| window == b"..") {
        return Err(CacheError::invalid_input("namespace must not contain '..'"));
    }
    if let Some(position) = bytes.iter().position(|&byte| !is_token_byte(byte)) {
        return Err(CacheError::invalid_input(format!(
            "namespace contains an invalid character at byte {position}"
        )));
    }
    Ok(())
}

/// Validates a namespace scope pattern for a principal.
///
/// A scope is `*`, an exact namespace, or a namespace prefix followed by
/// `/*` (for example `tenant:acme/*`).
pub fn validate_namespace_scope(scope: &str) -> Result<(), CacheError> {
    if scope == "*" {
        return Ok(());
    }
    if let Some(prefix) = scope.strip_suffix("/*") {
        if prefix.is_empty() {
            return Err(CacheError::invalid_input(
                "namespace scope prefix must not be empty",
            ));
        }
        if prefix.ends_with('/') {
            return Err(CacheError::invalid_input(
                "namespace scope prefix must not end with '/'",
            ));
        }
        return validate_namespace(prefix);
    }
    validate_namespace(scope)
}

/// Returns true when `namespace` is allowed by `scope`.
///
/// `scope` must be `*`, an exact namespace, or a prefix ending in `/*`.
/// A prefix scope matches namespaces that begin with `<prefix>/`; it does not
/// match the bare prefix itself. Invalid scopes never match.
pub fn namespace_matches_scope(namespace: &str, scope: &str) -> bool {
    if scope == "*" {
        return true;
    }
    if let Some(prefix) = scope.strip_suffix("/*") {
        if validate_namespace_scope(scope).is_err() {
            return false;
        }
        return namespace
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'));
    }
    namespace == scope
}

/// Validates a canonical-key schema.
///
/// A schema is 1..=128 bytes long and contains only the identifier characters
/// `A-Z a-z 0-9 . _ : / -`.
pub fn validate_schema(schema: &str) -> Result<(), CacheError> {
    let bytes = schema.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_SCHEMA_BYTES {
        return Err(CacheError::invalid_input(format!(
            "schema must be 1..={MAX_SCHEMA_BYTES} identifier characters"
        )));
    }
    if bytes.iter().any(|&byte| !is_token_byte(byte)) {
        return Err(CacheError::invalid_input(
            "schema contains an invalid character; allowed characters are A-Z a-z 0-9 . _ : / -",
        ));
    }
    Ok(())
}

/// Validates one tag: 1..=128 bytes using only `A-Z a-z 0-9 . _ : / -`.
pub fn validate_tag(tag: &str) -> Result<(), CacheError> {
    let bytes = tag.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_TAG_BYTES {
        return Err(CacheError::invalid_input(format!(
            "tag must be 1..={MAX_TAG_BYTES} UTF-8 bytes"
        )));
    }
    if bytes.iter().any(|&byte| !is_token_byte(byte)) {
        return Err(CacheError::invalid_input(
            "tag contains an invalid character; allowed characters are A-Z a-z 0-9 . _ : / -",
        ));
    }
    Ok(())
}

/// Validates tags and removes duplicates, preserving first-occurrence order.
///
/// `tags` may contain at most `max_tags` items. The item limit applies to the
/// input list before duplicates are removed. Each tag must satisfy
/// [`validate_tag`].
pub fn validate_tags(tags: &[String], max_tags: u64) -> Result<Vec<String>, CacheError> {
    if tags.len() as u64 > max_tags {
        return Err(CacheError::invalid_input(format!(
            "too many tags: {} given, maximum is {max_tags}",
            tags.len()
        )));
    }
    let mut seen = HashSet::with_capacity(tags.len());
    let mut normalized = Vec::with_capacity(tags.len());
    for tag in tags {
        validate_tag(tag)?;
        if seen.insert(tag.as_str()) {
            normalized.push(tag.clone());
        }
    }
    Ok(normalized)
}

/// Validates one data subject: 1..=128 UTF-8 bytes with no control characters.
pub fn validate_subject(subject: &str) -> Result<(), CacheError> {
    let bytes = subject.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_SUBJECT_BYTES {
        return Err(CacheError::invalid_input(format!(
            "subject must be 1..={MAX_SUBJECT_BYTES} UTF-8 bytes"
        )));
    }
    if subject.chars().any(char::is_control) {
        return Err(CacheError::invalid_input(
            "subject must not contain control characters",
        ));
    }
    Ok(())
}

/// Validates subjects and removes duplicates, preserving first-occurrence order.
///
/// `subjects` may contain at most `max_subjects` items. The item limit applies
/// to the input list before duplicates are removed. Each subject must satisfy
/// [`validate_subject`].
pub fn validate_subjects(
    subjects: &[String],
    max_subjects: u64,
) -> Result<Vec<String>, CacheError> {
    if subjects.len() as u64 > max_subjects {
        return Err(CacheError::invalid_input(format!(
            "too many subjects: {} given, maximum is {max_subjects}",
            subjects.len()
        )));
    }
    let mut seen = HashSet::with_capacity(subjects.len());
    let mut normalized = Vec::with_capacity(subjects.len());
    for subject in subjects {
        validate_subject(subject)?;
        if seen.insert(subject.as_str()) {
            normalized.push(subject.clone());
        }
    }
    Ok(normalized)
}

/// Validates a content type.
///
/// The content type must be 1..=256 bytes and contain no control characters.
pub fn validate_content_type(content_type: &str) -> Result<(), CacheError> {
    let bytes = content_type.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_CONTENT_TYPE_BYTES {
        return Err(CacheError::invalid_input(format!(
            "content_type must be 1..={MAX_CONTENT_TYPE_BYTES} UTF-8 bytes"
        )));
    }
    if content_type.chars().any(char::is_control) {
        return Err(CacheError::invalid_input(
            "content_type must not contain control characters",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn namespace_accepts_spec_examples() {
        for name in [
            "a",
            "tenant:acme",
            "tenant:acme/cache",
            "A-Z_0.9:x/y",
            "a.b",
            "0",
            &"a".repeat(128),
        ] {
            assert!(validate_namespace(name).is_ok(), "should accept {name:?}");
        }
    }

    #[test]
    fn namespace_rejects_invalid_values() {
        let too_long = "a".repeat(129);
        for name in [
            "",
            " ",
            "-abc",
            ".abc",
            "_abc",
            ":abc",
            "/abc",
            "abc/",
            "a//",
            "a..b",
            "..",
            "a*b",
            "a b",
            "abc\n",
            "caf\u{e9}",
            "a\tb",
            "*",
            too_long.as_str(),
        ] {
            let err = validate_namespace(name).expect_err("should reject");
            assert_eq!(err.code(), "invalid_input");
        }
    }

    #[test]
    fn namespace_boundary_is_bytes_not_chars() {
        // 64 x 2-byte characters = 128 bytes, but non-ASCII is not allowed.
        let multibyte = "\u{e9}".repeat(64);
        assert!(validate_namespace(&multibyte).is_err());
        let max = format!("a{}", "b".repeat(127));
        assert!(validate_namespace(&max).is_ok());
    }

    #[test]
    fn scopes_validate_and_match() {
        assert!(validate_namespace_scope("*").is_ok());
        assert!(validate_namespace_scope("tenant:acme").is_ok());
        assert!(validate_namespace_scope("tenant:acme/*").is_ok());
        assert!(validate_namespace_scope("a/b/c/*").is_ok());
        for scope in [
            "",
            "/*",
            "a/*b",
            "tenant:acme*",
            "a/../*",
            "**",
            "a//*",
            "a b/*",
        ] {
            assert!(validate_namespace_scope(scope).is_err(), "scope {scope:?}");
        }

        assert!(namespace_matches_scope("anything", "*"));
        assert!(namespace_matches_scope("tenant:acme", "tenant:acme"));
        assert!(!namespace_matches_scope("tenant:acme/x", "tenant:acme"));
        assert!(namespace_matches_scope("tenant:acme/x", "tenant:acme/*"));
        assert!(namespace_matches_scope("tenant:acme/x/y", "tenant:acme/*"));
        assert!(!namespace_matches_scope("tenant:acme", "tenant:acme/*"));
        assert!(!namespace_matches_scope("tenant:acme2/x", "tenant:acme/*"));
        assert!(!namespace_matches_scope("tenant:other", "tenant:acme/*"));
        assert!(!namespace_matches_scope("anything", "bad scope"));
        assert!(!namespace_matches_scope("anything", "/*"));
    }

    #[test]
    fn tags_validate_and_deduplicate() {
        assert!(validate_tag("a").is_ok());
        assert!(validate_tag("-leading-dash").is_ok());
        assert!(validate_tag("tag:v1/2.0_a-b").is_ok());
        assert!(validate_tag(&"t".repeat(128)).is_ok());
        for tag in ["", "a b", "a\n", "caf\u{e9}", "*", "a?b", &"t".repeat(129)] {
            assert!(validate_tag(tag).is_err(), "tag {tag:?}");
        }

        let normalized = validate_tags(&strings(&["b", "a", "b", "c", "a"]), 32).unwrap();
        assert_eq!(normalized, strings(&["b", "a", "c"]));
    }

    #[test]
    fn tags_enforce_count_limit_before_dedup() {
        let tags = strings(&["a", "a", "a"]);
        assert!(validate_tags(&tags, 3).is_ok());
        assert!(validate_tags(&tags, 2).is_err());
        assert!(validate_tags(&[], 0).is_ok());
    }

    #[test]
    fn subjects_validate_and_deduplicate() {
        assert!(validate_subject("user:42").is_ok());
        assert!(validate_subject("caf\u{e9} \u{1f600}").is_ok());
        assert!(validate_subject(&"s".repeat(128)).is_ok());
        for subject in ["", "a\0b", "a\nb", "a\tb", "a\u{7f}b", &"s".repeat(129)] {
            assert!(validate_subject(subject).is_err(), "subject {subject:?}");
        }
        let normalized = validate_subjects(&strings(&["u2", "u1", "u2"]), 32).unwrap();
        assert_eq!(normalized, strings(&["u2", "u1"]));
        assert!(validate_subjects(&strings(&["u1", "u1", "u1"]), 2).is_err());
    }

    #[test]
    fn content_type_validates() {
        assert!(validate_content_type("application/octet-stream").is_ok());
        assert!(validate_content_type("text/plain; charset=utf-8").is_ok());
        assert!(validate_content_type("").is_err());
        assert!(validate_content_type("text/plain\r\n").is_err());
        assert!(validate_content_type(&"c".repeat(257)).is_err());
        assert!(validate_content_type(&"c".repeat(256)).is_ok());
    }
}
