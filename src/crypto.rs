//! Encryption at rest for the bot's state and character cards.
//!
//! `seal`/`open`: XChaCha20-Poly1305 (authenticated, random 24-byte nonce) with the key derived
//! from the secret via HKDF-SHA256. Format: "CRW2" || nonce || ciphertext+tag.
//!
//! The hand-written ChaCha20 below is kept only so `decrypt_legacy` can read state files written
//! by older versions (unauthenticated, time-derived nonce). Nothing new is written in that format.

use chacha20poly1305::aead::{Aead, Generate, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use sha2::Sha256;

const MAGIC: &[u8; 4] = b"CRW2";
const NONCE_LEN: usize = 24;

/// Separate the archive from settings and from other Signal accounts.
pub fn derive(secret: &str, scope: &[u8]) -> String {
    use base64::Engine;
    let mut key = [0; 32];
    Hkdf::<Sha256>::new(Some(b"crawly history v1"), secret.as_bytes())
        .expand(scope, &mut key)
        .expect("fixed HKDF output");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key)
}

pub fn random_secret() -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(XNonce::generate())
}

/// Ephemeral working state. Never write these buffers or this key to disk.
#[derive(Clone)]
pub struct Private(Vec<u8>);

impl Private {
    fn key() -> &'static str {
        static KEY: std::sync::LazyLock<String> = std::sync::LazyLock::new(random_secret);
        &KEY
    }

    pub fn new<T: serde::Serialize + ?Sized>(value: &T) -> Self {
        Self(seal(
            Self::key(),
            &zeroize::Zeroizing::new(serde_json::to_vec(value).expect("serialize working state")),
        ))
    }

    pub fn read<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&zeroize::Zeroizing::new(
            open(Self::key(), &self.0).expect("authenticate working state"),
        ))
        .expect("decode working state")
    }

    pub fn bytes(data: &[u8]) -> Self {
        Self(seal(Self::key(), data))
    }
    pub fn open_bytes(&self) -> Vec<u8> {
        open(Self::key(), &self.0).expect("authenticate working bytes")
    }
}

fn cipher(secret: &str) -> XChaCha20Poly1305 {
    let hk = Hkdf::<Sha256>::new(Some(b"signal-bot-crawly state v2"), secret.as_bytes());
    let mut key = [0u8; 32];
    hk.expand(b"xchacha20poly1305 key", &mut key)
        .expect("32 bytes is a valid HKDF-SHA256 output length");
    XChaCha20Poly1305::new(&key.into())
}

/// Whether `data` is in the current authenticated format.
pub fn is_sealed(data: &[u8]) -> bool {
    data.starts_with(MAGIC)
}

/// Encrypt and authenticate `plaintext`.
pub fn seal(secret: &str, plaintext: &[u8]) -> Vec<u8> {
    let nonce = XNonce::generate();
    let ciphertext = cipher(secret)
        .encrypt(&nonce, plaintext)
        .expect("XChaCha20-Poly1305 encryption cannot fail for in-memory buffers");
    let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + ciphertext.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    out
}

/// Verify and decrypt data produced by `seal`. Fails on a wrong secret or any tampering.
pub fn open(secret: &str, data: &[u8]) -> Result<Vec<u8>, String> {
    if !is_sealed(data) || data.len() < MAGIC.len() + NONCE_LEN {
        return Err("Not a sealed file".to_string());
    }
    let nonce_bytes = &data[MAGIC.len()..MAGIC.len() + NONCE_LEN];
    let nonce = XNonce::try_from(nonce_bytes).map_err(|_| "Bad nonce".to_string())?;
    cipher(secret)
        .decrypt(&nonce, &data[MAGIC.len() + NONCE_LEN..])
        .map_err(|_| "Decryption failed (wrong key or tampered data)".to_string())
}

/// ChaCha20 quarter round operation.
fn quarter_round(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(16);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(12);

    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(8);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(7);
}

/// Generate a 64-byte keystream block for the given key, nonce, and block counter.
fn chacha20_block(key: &[u8; 32], nonce: &[u8; 12], counter: u32) -> [u8; 64] {
    // "expand 32-byte k" constant
    let mut state: [u32; 16] = [
        0x61707865,
        0x3320646e,
        0x79622d32,
        0x6b206574,
        u32::from_le_bytes([key[0], key[1], key[2], key[3]]),
        u32::from_le_bytes([key[4], key[5], key[6], key[7]]),
        u32::from_le_bytes([key[8], key[9], key[10], key[11]]),
        u32::from_le_bytes([key[12], key[13], key[14], key[15]]),
        u32::from_le_bytes([key[16], key[17], key[18], key[19]]),
        u32::from_le_bytes([key[20], key[21], key[22], key[23]]),
        u32::from_le_bytes([key[24], key[25], key[26], key[27]]),
        u32::from_le_bytes([key[28], key[29], key[30], key[31]]),
        counter,
        u32::from_le_bytes([nonce[0], nonce[1], nonce[2], nonce[3]]),
        u32::from_le_bytes([nonce[4], nonce[5], nonce[6], nonce[7]]),
        u32::from_le_bytes([nonce[8], nonce[9], nonce[10], nonce[11]]),
    ];

    let initial = state;

    // 20 rounds (10 column rounds + 10 diagonal rounds)
    for _ in 0..10 {
        // Column rounds
        quarter_round(&mut state, 0, 4, 8, 12);
        quarter_round(&mut state, 1, 5, 9, 13);
        quarter_round(&mut state, 2, 6, 10, 14);
        quarter_round(&mut state, 3, 7, 11, 15);
        // Diagonal rounds
        quarter_round(&mut state, 0, 5, 10, 15);
        quarter_round(&mut state, 1, 6, 11, 12);
        quarter_round(&mut state, 2, 7, 8, 13);
        quarter_round(&mut state, 3, 4, 9, 14);
    }

    // Add initial state
    for i in 0..16 {
        state[i] = state[i].wrapping_add(initial[i]);
    }

    // Serialize to bytes
    let mut output = [0u8; 64];
    for i in 0..16 {
        let bytes = state[i].to_le_bytes();
        output[i * 4..i * 4 + 4].copy_from_slice(&bytes);
    }
    output
}

/// Encrypt or decrypt data using ChaCha20 (symmetric — same operation for both).
fn chacha20_xor(key: &[u8; 32], nonce: &[u8; 12], data: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(data.len());

    // RFC 8439 starts the block counter at 1.
    for (counter, chunk) in (1_u32..).zip(data.chunks(64)) {
        let keystream = chacha20_block(key, nonce, counter);
        for (i, &byte) in chunk.iter().enumerate() {
            output.push(byte ^ keystream[i]);
        }
    }

    output
}

/// Derive a 256-bit key from an arbitrary-length secret using repeated hashing.
/// This is a simple key derivation — not HKDF, but sufficient for our use case
/// where the input (API key JWT) already has high entropy.
fn derive_key(secret: &[u8]) -> [u8; 32] {
    // Simple Davies-Meyer-like construction using ChaCha20 itself as a PRF
    let mut key = [0u8; 32];

    // Initial mixing: fold the secret into 32 bytes
    for (i, &byte) in secret.iter().enumerate() {
        key[i % 32] ^= byte;
        // Rotate to spread entropy
        key[i % 32] = key[i % 32].wrapping_add(byte).rotate_left(3);
    }

    // Run ChaCha20 on the mixed key to produce a well-distributed key
    let nonce = [0u8; 12];
    let block = chacha20_block(&key, &nonce, 0);
    key.copy_from_slice(&block[..32]);

    key
}

/// Decrypt the legacy format: 12-byte nonce prepended to unauthenticated ChaCha20 ciphertext.
pub fn decrypt_legacy(secret: &str, data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 12 {
        return Err("Data too short to contain nonce".to_string());
    }

    let key = derive_key(secret.as_bytes());
    let nonce: [u8; 12] = data[..12].try_into().unwrap();
    let ciphertext = &data[12..];

    Ok(chacha20_xor(&key, &nonce, ciphertext))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_seal_open_roundtrip() {
        let sealed = seal("secret", b"persona\t2");
        assert!(is_sealed(&sealed));
        assert_eq!(open("secret", &sealed).unwrap(), b"persona\t2");
    }

    #[test]
    fn test_seal_uses_fresh_nonces() {
        assert_ne!(seal("k", b"same"), seal("k", b"same"));
    }

    #[test]
    fn test_open_rejects_wrong_key_and_tampering() {
        let mut sealed = seal("right", b"card bytes");
        assert!(open("wrong", &sealed).is_err());
        let last = sealed.len() - 1;
        sealed[last] ^= 1;
        assert!(open("right", &sealed).is_err());
        assert!(open("right", b"CRW2short").is_err());
    }

    #[test]
    fn test_decrypt_legacy_too_short() {
        assert!(decrypt_legacy("key", &[0u8; 5]).is_err());
    }

    #[test]
    fn test_decrypt_legacy_known_layout() {
        // Legacy format: nonce || plaintext XOR ChaCha20(derive_key(secret), nonce, counter 1)
        let nonce = [7u8; 12];
        let key = derive_key(b"old-secret");
        let mut data = nonce.to_vec();
        data.extend(chacha20_xor(&key, &nonce, b"group.a\tmodel"));
        assert_eq!(
            decrypt_legacy("old-secret", &data).unwrap(),
            b"group.a\tmodel"
        );
    }

    // RFC 8439 Section 2.3.2 test vector
    #[test]
    fn test_chacha20_block_rfc_vector() {
        let key: [u8; 32] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b,
            0x1c, 0x1d, 0x1e, 0x1f,
        ];
        let nonce: [u8; 12] = [
            0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x00, 0x4a, 0x00, 0x00, 0x00, 0x00,
        ];
        let block = chacha20_block(&key, &nonce, 1);
        assert_eq!(block[..4], [0x10, 0xf1, 0xe7, 0xe4]);
    }
}
