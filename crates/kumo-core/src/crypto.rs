use aes::Aes256;
use aes_gcm::{AeadInPlace, Aes256Gcm, KeyInit, Nonce, Tag};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use ctr::Ctr128BE;
use ctr::cipher::{KeyIvInit, StreamCipher};
use rand::RngCore;
use scrypt::{Params as ScryptParams, scrypt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;
use unicode_normalization::UnicodeNormalization;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Exact Kumo scrypt parameters: N = 32768 (1 << 15), r = 8, p = 1.
pub const SCRYPT_LOG_N: u8 = 15;
pub const SCRYPT_R: u32 = 8;
pub const SCRYPT_P: u32 = 1;
pub const KEY_LEN: usize = 32;
pub const SALT_LEN: usize = 16;
pub const GCM_IV_LEN: usize = 12;
pub const GCM_TAG_LEN: usize = 16;
pub const CTR_IV_LEN: usize = 16;

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("The password must be at least 6 characters.")]
    PasswordTooShort,
    #[error("Wrong encryption password.")]
    WrongPassword,
    #[error("Invalid base64 encoding: {0}")]
    InvalidBase64(#[from] base64::DecodeError),
    #[error("Invalid key length: expected {expected}, got {actual}")]
    InvalidLength { expected: usize, actual: usize },
    #[error("Scrypt error: {0}")]
    Scrypt(String),
    #[error("AES-GCM encryption failed")]
    EncryptionFailed,
}

/// 32-byte master key zeroized on drop.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct MasterKey([u8; KEY_LEN]);

impl MasterKey {
    pub fn new(bytes: [u8; KEY_LEN]) -> Self {
        Self(bytes)
    }

    pub fn from_slice(slice: &[u8]) -> Result<Self, CryptoError> {
        if slice.len() != KEY_LEN {
            return Err(CryptoError::InvalidLength {
                expected: KEY_LEN,
                actual: slice.len(),
            });
        }
        let mut arr = [0u8; KEY_LEN];
        arr.copy_from_slice(slice);
        Ok(Self(arr))
    }

    pub fn from_base64(b64: &str) -> Result<Self, CryptoError> {
        let bytes = decode_base64_lenient(b64)?;
        Self::from_slice(&bytes)
    }

    pub fn to_base64(&self) -> String {
        BASE64.encode(self.0)
    }

    pub fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }

    pub fn generate() -> Self {
        let mut bytes = [0u8; KEY_LEN];
        rand::rng().fill_bytes(&mut bytes);
        Self(bytes)
    }

    /// Short non-reversible fingerprint of the key (`idChave` in `src/cifra.js`).
    pub fn id(&self) -> String {
        key_id(&self.0)
    }
}

impl std::fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MasterKey").field("id", &self.id()).finish()
    }
}

/// Wrapped key vault stored in `indice.json` under `meta.cifra`.
/// Field names match `src/cifra.js` verbatim for 100% compatibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyVault {
    pub v: u32,
    pub id: String,
    pub sal: String,
    pub iv: String,
    pub chave: String,
    pub tag: String,
    pub at: i64,
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn decode_base64_lenient(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    let trimmed = s.trim();
    match BASE64.decode(trimmed) {
        Ok(v) => Ok(v),
        Err(_) => {
            use base64::engine::general_purpose::STANDARD_NO_PAD;
            STANDARD_NO_PAD.decode(trimmed.trim_end_matches('='))
        }
    }
}

/// Derive a 32-byte key from password (NFC normalized) and salt using scrypt(N=32768, r=8, p=1).
pub fn derive_key(password: &str, salt: &[u8]) -> Result<[u8; KEY_LEN], CryptoError> {
    let normalized: String = password.nfc().collect();
    let params = ScryptParams::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P, KEY_LEN)
        .map_err(|e| CryptoError::Scrypt(e.to_string()))?;
    let mut output = [0u8; KEY_LEN];
    scrypt(normalized.as_bytes(), salt, &params, &mut output)
        .map_err(|e| CryptoError::Scrypt(e.to_string()))?;
    Ok(output)
}

/// Short fingerprint of the master key (`idChave` in `src/cifra.js`).
/// `sha256("kumo-id" || key).hex()[..16]`
pub fn key_id(key: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"kumo-id");
    hasher.update(key);
    let digest = hasher.finalize();
    hex::encode(&digest[..8])
}

/// Generate a random 32-byte master key and wrap it with `password` (`criarCofre`).
pub fn create_vault(password: &str) -> Result<(MasterKey, KeyVault), CryptoError> {
    let key = MasterKey::generate();
    let vault = wrap_key(&key, password)?;
    Ok((key, vault))
}

/// Wrap an existing master key with `password` using scrypt + AES-256-GCM (`embrulhar`).
pub fn wrap_key(key: &MasterKey, password: &str) -> Result<KeyVault, CryptoError> {
    if password.encode_utf16().count() < 6 {
        return Err(CryptoError::PasswordTooShort);
    }
    let mut salt = [0u8; SALT_LEN];
    let mut iv = [0u8; GCM_IV_LEN];
    rand::rng().fill_bytes(&mut salt);
    rand::rng().fill_bytes(&mut iv);
    wrap_key_with_nonce(key, password, &salt, &iv, now_millis())
}

/// Deterministic variant of `wrap_key` for testing and vector verification.
pub fn wrap_key_with_nonce(
    key: &MasterKey,
    password: &str,
    salt: &[u8; SALT_LEN],
    iv: &[u8; GCM_IV_LEN],
    at: i64,
) -> Result<KeyVault, CryptoError> {
    if password.encode_utf16().count() < 6 {
        return Err(CryptoError::PasswordTooShort);
    }
    let mut kek = derive_key(password, salt)?;
    let cipher = Aes256Gcm::new_from_slice(&kek).map_err(|_| CryptoError::EncryptionFailed)?;
    kek.zeroize();

    let mut buffer = key.as_bytes().to_vec();
    let nonce = Nonce::from_slice(iv);
    let tag = cipher
        .encrypt_in_place_detached(nonce, b"", &mut buffer)
        .map_err(|_| CryptoError::EncryptionFailed)?;

    Ok(KeyVault {
        v: 1,
        id: key.id(),
        sal: BASE64.encode(salt),
        iv: BASE64.encode(iv),
        chave: BASE64.encode(&buffer),
        tag: BASE64.encode(tag.as_slice()),
        at,
    })
}

/// Open a `KeyVault` using `password` (`abrirCofre`).
pub fn open_vault(vault: &KeyVault, password: &str) -> Result<MasterKey, CryptoError> {
    let salt = decode_base64_lenient(&vault.sal).map_err(|_| CryptoError::WrongPassword)?;
    let iv = decode_base64_lenient(&vault.iv).map_err(|_| CryptoError::WrongPassword)?;
    let mut ciphertext =
        decode_base64_lenient(&vault.chave).map_err(|_| CryptoError::WrongPassword)?;
    let tag_bytes = decode_base64_lenient(&vault.tag).map_err(|_| CryptoError::WrongPassword)?;

    if iv.len() != GCM_IV_LEN || tag_bytes.len() != GCM_TAG_LEN {
        return Err(CryptoError::WrongPassword);
    }

    let mut kek = derive_key(password, &salt).map_err(|_| CryptoError::WrongPassword)?;
    let cipher = Aes256Gcm::new_from_slice(&kek).map_err(|_| CryptoError::WrongPassword)?;
    kek.zeroize();

    let nonce = Nonce::from_slice(&iv);
    let tag = Tag::from_slice(&tag_bytes);
    cipher
        .decrypt_in_place_detached(nonce, b"", &mut ciphertext, tag)
        .map_err(|_| CryptoError::WrongPassword)?;

    let res = MasterKey::from_slice(&ciphertext).map_err(|_| CryptoError::WrongPassword);
    ciphertext.zeroize();
    res
}

/// Compute the 128-bit big-endian AES-CTR counter block at arbitrary byte `offset` (`contador`).
pub fn ctr_counter_at(iv: &[u8; CTR_IV_LEN], offset: u64) -> [u8; CTR_IV_LEN] {
    let base = u128::from_be_bytes(*iv);
    let block_offset = (offset / 16) as u128;
    base.wrapping_add(block_offset).to_be_bytes()
}

/// Encrypt or decrypt `buf` in place at arbitrary byte `offset` using AES-256-CTR (`aplicarCTR`).
/// Handles non-16-byte-aligned offsets, block boundaries, and offsets > 4 GiB.
pub fn apply_ctr_in_place(
    key: &MasterKey,
    iv_b64: &str,
    offset: u64,
    buf: &mut [u8],
) -> Result<(), CryptoError> {
    let iv_vec = decode_base64_lenient(iv_b64)?;
    if iv_vec.len() != CTR_IV_LEN {
        return Err(CryptoError::InvalidLength {
            expected: CTR_IV_LEN,
            actual: iv_vec.len(),
        });
    }
    let mut iv = [0u8; CTR_IV_LEN];
    iv.copy_from_slice(&iv_vec);
    apply_ctr_raw_in_place(key.as_bytes(), &iv, offset, buf);
    Ok(())
}

/// Encrypt or decrypt `buf` in place using raw key and 16-byte IV at arbitrary byte `offset`.
pub fn apply_ctr_raw_in_place(
    key: &[u8; KEY_LEN],
    iv: &[u8; CTR_IV_LEN],
    offset: u64,
    buf: &mut [u8],
) {
    if buf.is_empty() {
        return;
    }
    let counter = ctr_counter_at(iv, offset);
    let mut cipher = Ctr128BE::<Aes256>::new(key.into(), &counter.into());
    let skip = (offset % 16) as usize;
    if skip > 0 {
        let mut discard = [0u8; 16];
        cipher.apply_keystream(&mut discard[..skip]);
    }
    cipher.apply_keystream(buf);
}

/// Convenience allocating variant of `apply_ctr_in_place`.
pub fn apply_ctr(
    key: &MasterKey,
    iv_b64: &str,
    offset: u64,
    data: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let mut out = data.to_vec();
    apply_ctr_in_place(key, iv_b64, offset, &mut out)?;
    Ok(out)
}

/// Streaming AES-256-CTR encryptor for new file uploads (`novoCifrador`).
pub struct CtrStreamCipher {
    iv: [u8; CTR_IV_LEN],
    cipher: Ctr128BE<Aes256>,
}

impl CtrStreamCipher {
    pub fn new(key: &MasterKey) -> Self {
        let mut iv = [0u8; CTR_IV_LEN];
        rand::rng().fill_bytes(&mut iv);
        Self::with_iv(key, iv)
    }

    pub fn with_iv(key: &MasterKey, iv: [u8; CTR_IV_LEN]) -> Self {
        let cipher = Ctr128BE::<Aes256>::new(key.as_bytes().into(), &iv.into());
        Self { iv, cipher }
    }

    pub fn iv_bytes(&self) -> &[u8; CTR_IV_LEN] {
        &self.iv
    }

    pub fn iv_base64(&self) -> String {
        BASE64.encode(self.iv)
    }

    pub fn apply_in_place(&mut self, buf: &mut [u8]) {
        self.cipher.apply_keystream(buf);
    }

    pub fn encrypt_chunk(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = data.to_vec();
        self.cipher.apply_keystream(&mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_roundtrip_and_wrong_password() {
        let (key, vault) = create_vault("my-secret-pass").unwrap();
        assert_eq!(vault.v, 1);
        assert_eq!(vault.id, key.id());
        assert_eq!(vault.id.len(), 16);

        let opened = open_vault(&vault, "my-secret-pass").unwrap();
        assert_eq!(opened.as_bytes(), key.as_bytes());

        let err = open_vault(&vault, "wrong-password").unwrap_err();
        assert!(matches!(err, CryptoError::WrongPassword));
    }

    #[test]
    fn vault_nfc_normalization() {
        // "café" in NFC vs NFD (e + combining acute accent)
        let nfc = "caf\u{00e9}123";
        let nfd = "cafe\u{0301}123";
        let (key, vault) = create_vault(nfc).unwrap();
        let opened = open_vault(&vault, nfd).unwrap();
        assert_eq!(opened.as_bytes(), key.as_bytes());
    }

    #[test]
    fn password_too_short_rejected() {
        let err = create_vault("12345").unwrap_err();
        assert!(matches!(err, CryptoError::PasswordTooShort));
    }

    #[test]
    fn ctr_arbitrary_offsets_and_over_4gb() {
        let key = MasterKey::generate();
        let mut stream = CtrStreamCipher::new(&key);
        let iv_b64 = stream.iv_base64();

        let plain: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
        let ct = stream.encrypt_chunk(&plain);

        // Decrypt unaligned slices crossing multiple 16-byte boundaries
        for &(off, len) in &[(0usize, 1), (1, 15), (7, 33), (15, 2), (16, 48), (19, 500)] {
            let dec = apply_ctr(&key, &iv_b64, off as u64, &ct[off..off + len]).unwrap();
            assert_eq!(dec, plain[off..off + len]);
        }

        // Offset > 4 GiB (0x1_0000_0005)
        let huge_offset: u64 = (1u64 << 32) + 5;
        let sample = b"hello world across 4GB boundary and 16B blocks!";
        let enc_huge = apply_ctr(&key, &iv_b64, huge_offset, sample).unwrap();
        assert_ne!(enc_huge.as_slice(), sample);
        let dec_huge = apply_ctr(&key, &iv_b64, huge_offset, &enc_huge).unwrap();
        assert_eq!(dec_huge.as_slice(), sample);

        // Counter wraparound at u128::MAX
        let max_iv = [0xffu8; 16];
        let ctr_next = ctr_counter_at(&max_iv, 16);
        assert_eq!(ctr_next, [0u8; 16]);
    }
}
