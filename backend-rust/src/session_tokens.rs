//! Token primitives for reading and issuing Python-compatible v1 sessions.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use rand::{RngCore, rngs::OsRng};
use sha2::Sha256;
use subtle::ConstantTimeEq;

/// Match Python's fullmatch against 43 ASCII base64url characters.
pub fn valid_cookie_token(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Generate the equivalent of Python's secrets.token_urlsafe(32).
pub fn new_cookie_token() -> Result<String, rand::Error> {
    let mut bytes = [0u8; 32];
    OsRng.try_fill_bytes(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Return the lowercase HMAC stored in anonymous_sessions.token_hash.
pub fn token_hash(token: &str, pepper: &[u8]) -> Option<String> {
    valid_cookie_token(token).then(|| keyed_hash(pepper, b"session:", token))
}

pub fn verify_cookie_token(token: &str, pepper: &[u8], stored_hash: &str) -> bool {
    token_hash(token, pepper)
        .is_some_and(|expected| bool::from(expected.as_bytes().ct_eq(stored_hash.as_bytes())))
}

/// Pass the session UUID in its canonical lowercase, hyphenated display form.
pub fn csrf_token(session_id: &str, pepper: &[u8]) -> String {
    keyed_hash(pepper, b"csrf:", session_id)
}

pub fn verify_csrf(session_id: &str, pepper: &[u8], proof: &str) -> bool {
    bool::from(
        csrf_token(session_id, pepper)
            .as_bytes()
            .ct_eq(proof.as_bytes()),
    )
}

fn keyed_hash(pepper: &[u8], domain: &[u8], value: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(pepper).expect("HMAC accepts any key length");
    mac.update(domain);
    mac.update(value.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_python_authentication_fixture() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/rust_parity_v1.json")).unwrap();
        let authentication = &fixture["authentication"];
        let input = &authentication["input"];
        let expected = &authentication["expected"];
        let pepper = input["pepper"].as_str().unwrap().as_bytes();
        let cookie = input["cookie_token"].as_str().unwrap();
        let session_id = input["session_id"].as_str().unwrap();
        let stored_hash = expected["token_hash"].as_str().unwrap();
        let proof = expected["csrf_token"].as_str().unwrap();

        assert_eq!(token_hash(cookie, pepper).as_deref(), Some(stored_hash));
        assert_eq!(csrf_token(session_id, pepper), proof);
        assert!(verify_cookie_token(cookie, pepper, stored_hash));
        assert!(verify_csrf(session_id, pepper, proof));
        assert!(!verify_cookie_token(cookie, b"another pepper", stored_hash));
        assert!(!verify_cookie_token(cookie, pepper, proof));
        assert!(!verify_csrf(session_id, pepper, stored_hash));
        assert!(!verify_csrf(session_id, pepper, ""));
    }

    #[test]
    fn matches_python_cookie_grammar() {
        let token = "A".repeat(42);
        // Python validates grammar even when pad bits in the last character are nonzero.
        assert!(valid_cookie_token(&format!("{token}_")));
        assert!(valid_cookie_token(&format!("{token}-")));
        assert!(!valid_cookie_token(&token));
        for suffix in ["=", "/", "+", "é", "\n", "AA"] {
            assert!(token_hash(&format!("{token}{suffix}"), b"test key").is_none());
        }
    }

    #[test]
    fn generated_cookie_encodes_32_bytes_without_padding() {
        let token = new_cookie_token().unwrap();
        assert!(valid_cookie_token(&token));
        assert_eq!(URL_SAFE_NO_PAD.decode(token).unwrap().len(), 32);
    }
}
