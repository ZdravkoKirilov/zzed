//! Passphrase to key with Argon2id, then XChaCha20-Poly1305 over zstd-compressed text.

use anyhow::{Context as _, Result, anyhow};
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{
    AeadCore as _, KeyInit as _, XChaCha20Poly1305, XNonce,
    aead::{Aead as _, OsRng, Payload, rand_core::RngCore as _},
};

const FORMAT_VERSION: u8 = 1;
const NONCE_BYTES: usize = 24;
const SALT_BYTES: usize = 16;
const KEY_BYTES: usize = 32;
const COMPRESSION_LEVEL: i32 = 3;
const KEY_CHECK: &[u8] = b"zzed cloud sync key check";
const KEY_CHECK_LABEL: &str = "key-check";

pub struct EncryptionKey(XChaCha20Poly1305);

pub(crate) fn new_salt() -> Vec<u8> {
    let mut salt = vec![0; SALT_BYTES];
    OsRng.fill_bytes(&mut salt);
    salt
}

/// Every device must use the same parameters, so changing them needs a new schema version.
fn argon2_params() -> Result<Params> {
    let (memory_kib, iterations) = if cfg!(test) { (64, 1) } else { (64 * 1024, 3) };
    Params::new(memory_kib, iterations, 1, Some(KEY_BYTES))
        .map_err(|error| anyhow!("Argon2 parameters: {error}"))
}

impl EncryptionKey {
    /// Slow on purpose; run it on a background thread.
    pub fn derive(passphrase: &str, salt: &[u8]) -> Result<Self> {
        let mut key = [0; KEY_BYTES];
        Argon2::new(Algorithm::Argon2id, Version::V0x13, argon2_params()?)
            .hash_password_into(passphrase.as_bytes(), salt, &mut key)
            .map_err(|error| anyhow!("deriving the key: {error}"))?;
        Ok(Self(XChaCha20Poly1305::new(&key.into())))
    }

    /// `label` says where the result is stored. It isn't secret, but decrypting with
    /// another label fails, so rows can't be swapped in the database unnoticed.
    pub fn encrypt(&self, label: &str, plaintext: &[u8]) -> Result<Vec<u8>> {
        let compressed =
            zstd::encode_all(plaintext, COMPRESSION_LEVEL).context("compressing before upload")?;
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let ciphertext = self
            .0
            .encrypt(
                &nonce,
                Payload {
                    msg: &compressed,
                    aad: label.as_bytes(),
                },
            )
            .map_err(|_| anyhow!("encryption failed"))?;
        let mut blob = Vec::with_capacity(1 + NONCE_BYTES + ciphertext.len());
        blob.push(FORMAT_VERSION);
        blob.extend_from_slice(&nonce);
        blob.extend_from_slice(&ciphertext);
        Ok(blob)
    }

    pub fn decrypt(&self, label: &str, blob: &[u8]) -> Result<Vec<u8>> {
        let (version, rest) = blob.split_first().context("empty encrypted value")?;
        anyhow::ensure!(
            *version == FORMAT_VERSION,
            "encrypted with a newer version of Zzed"
        );
        let (nonce, ciphertext) = rest
            .split_at_checked(NONCE_BYTES)
            .context("truncated encrypted value")?;
        let compressed = self
            .0
            .decrypt(
                XNonce::from_slice(nonce),
                Payload {
                    msg: ciphertext,
                    aad: label.as_bytes(),
                },
            )
            .map_err(|_| anyhow!("wrong key, or damaged data"))?;
        zstd::decode_all(compressed.as_slice()).context("decompressing")
    }

    pub(crate) fn key_check(&self) -> Result<Vec<u8>> {
        self.encrypt(KEY_CHECK_LABEL, KEY_CHECK)
    }

    pub(crate) fn matches_key_check(&self, key_check: &[u8]) -> bool {
        self.decrypt(KEY_CHECK_LABEL, key_check)
            .is_ok_and(|plaintext| plaintext == KEY_CHECK)
    }
}
