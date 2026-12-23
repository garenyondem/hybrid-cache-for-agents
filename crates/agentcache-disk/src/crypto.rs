//! AEAD helpers for value encryption at rest (XChaCha20-Poly1305).

use agentcache_core::CacheError;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};

/// XChaCha20-Poly1305 nonce length in bytes.
pub(crate) const NONCE_LEN: usize = 24;
/// Poly1305 authentication tag length in bytes.
#[cfg(test)]
pub(crate) const TAG_LEN: usize = 16;

/// Domain separator mixed into every entry AAD.
const AAD_DOMAIN: &[u8] = b"agentcache.aead.v1";

/// Fills `N` bytes from the operating system random source.
///
/// Returns [`CacheError::Internal`] when the OS random source fails.
pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N], CacheError> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes)
        .map_err(|error| CacheError::Internal(format!("OS random source failed: {error}")))?;
    Ok(bytes)
}

/// Builds the associated data for an entry payload.
///
/// The AAD binds the format domain, namespace, disk id, entry version, and key
/// id. Each part is length-prefixed so field boundaries are unambiguous.
pub(crate) fn build_aad(namespace: &str, disk_id: &str, version: &str, key_id: &str) -> Vec<u8> {
    let mut aad = Vec::with_capacity(AAD_DOMAIN.len() + 20 + namespace.len() + disk_id.len());
    aad.extend_from_slice(AAD_DOMAIN);
    aad.push(0);
    for part in [
        namespace.as_bytes(),
        disk_id.as_bytes(),
        version.as_bytes(),
        key_id.as_bytes(),
    ] {
        let length = u32::try_from(part.len()).unwrap_or(u32::MAX);
        aad.extend_from_slice(&length.to_le_bytes());
        aad.extend_from_slice(part);
    }
    aad
}

/// Encrypts `plaintext` with `key` and `nonce` using XChaCha20-Poly1305.
pub(crate) fn encrypt(
    key: &[u8; 32],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CacheError> {
    let cipher = XChaCha20Poly1305::new(&Key::from(*key));
    cipher
        .encrypt(
            &XNonce::from(*nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| CacheError::Internal("AEAD encryption failed".to_string()))
}

/// Decrypts `ciphertext` with `key`, `nonce`, and `aad`.
///
/// Returns `Err(())` when the nonce length is wrong or authentication fails.
pub(crate) fn decrypt(
    key: &[u8; 32],
    nonce: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, ()> {
    let nonce_bytes: [u8; NONCE_LEN] = nonce.try_into().map_err(|_| ())?;
    let cipher = XChaCha20Poly1305::new(&Key::from(*key));
    cipher
        .decrypt(
            &XNonce::from(nonce_bytes),
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> [u8; 32] {
        [byte; 32]
    }

    #[test]
    fn encrypt_decrypt_round_trip_and_tag_overhead() {
        let nonce = [7u8; NONCE_LEN];
        let aad = build_aad("ns", "disk", "version", "k1");
        let ciphertext = encrypt(&key(1), &nonce, &aad, b"secret value").unwrap();
        assert_eq!(ciphertext.len(), b"secret value".len() + TAG_LEN);
        assert_ne!(&ciphertext[..b"secret".len()], b"secret");
        assert_eq!(
            decrypt(&key(1), &nonce, &aad, &ciphertext).unwrap(),
            b"secret value"
        );
    }

    #[test]
    fn tampering_and_wrong_contexts_fail_authentication() {
        let nonce = [9u8; NONCE_LEN];
        let aad = build_aad("ns", "disk", "version", "k1");
        let ciphertext = encrypt(&key(1), &nonce, &aad, b"secret value").unwrap();

        let mut tampered = ciphertext.clone();
        tampered[0] ^= 0x01;
        assert!(decrypt(&key(1), &nonce, &aad, &tampered).is_err());

        let mut truncated = ciphertext.clone();
        truncated.pop();
        assert!(decrypt(&key(1), &nonce, &aad, &truncated).is_err());

        assert!(decrypt(&key(2), &nonce, &aad, &ciphertext).is_err());
        assert!(decrypt(&key(1), &[8u8; NONCE_LEN], &aad, &ciphertext).is_err());
        assert!(decrypt(&key(1), &nonce[..12], &aad, &ciphertext).is_err());

        for changed in [
            build_aad("other", "disk", "version", "k1"),
            build_aad("ns", "other", "version", "k1"),
            build_aad("ns", "disk", "other", "k1"),
            build_aad("ns", "disk", "version", "k2"),
            Vec::new(),
        ] {
            assert!(decrypt(&key(1), &nonce, &changed, &ciphertext).is_err());
        }
    }

    #[test]
    fn aad_is_unambiguous_across_field_boundaries() {
        let first = build_aad("ab", "c", "v", "k");
        let second = build_aad("a", "bc", "v", "k");
        assert_ne!(first, second);
        assert_ne!(
            build_aad("a\0b", "c", "v", "k"),
            build_aad("a", "b\0c", "v", "k")
        );
    }

    #[test]
    fn random_bytes_are_not_constant() {
        let first = random_bytes::<16>().unwrap();
        let second = random_bytes::<16>().unwrap();
        assert_ne!(first, second);
        assert_ne!(first, [0u8; 16]);
    }
}
