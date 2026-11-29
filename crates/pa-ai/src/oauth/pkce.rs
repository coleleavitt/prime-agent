//! PKCE pair generation: a random 43-character verifier and its S256 challenge. The Codex flow
//! keeps its own copy (TS duplicates the helper per module the same way).

use base64::Engine as _;
use rand::Rng;
use sha2::{Digest, Sha256};

/// A PKCE pair: the verifier is the token-exchange secret, the
/// challenge travels in the authorization URL.
pub fn generate_pkce() -> (String, String) {
    let verifier = base64url(&random_bytes(32));
    let challenge = base64url(Sha256::digest(verifier.as_bytes()).as_slice());
    (verifier, challenge)
}

fn random_bytes(len: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; len];
    rand::thread_rng().fill(&mut bytes[..]);
    bytes
}

fn base64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}
