//! The v1 envelope shared by local vaults and portable backups. The purpose
//! comes from the caller, never the file, and is authenticated with the data.

use anyhow::{Context, Result, anyhow, ensure};
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305,
    aead::{Aead, Payload},
};
use data_encoding::BASE64URL_NOPAD as BASE64;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const VERSION: u32 = 1;
const CIPHER: &str = "xchacha20-poly1305";
const KDF: &str = "argon2id";
const MEMORY_KIB: u32 = 64 * 1024;
const ITERATIONS: u32 = 3;
const PARALLELISM: u32 = 1;
const KEY_LEN: usize = 32;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
pub(crate) const MAX_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(crate) enum Purpose {
    Passkeys,
    TotpBackup,
}

impl Purpose {
    fn aad(self) -> &'static [u8] {
        match self {
            Self::Passkeys => b"oksyd/passkeys/vault/v1",
            Self::TotpBackup => b"oksyd/totp/backup/v1",
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Envelope {
    version: u32,
    kdf: KeyDerivation,
    cipher: String,
    nonce: String,
    ciphertext: String,
}

#[derive(Deserialize, Serialize)]
struct KeyDerivation {
    algorithm: String,
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
    salt: String,
}

pub(crate) struct SealingKey {
    purpose: Purpose,
    key: Zeroizing<[u8; KEY_LEN]>,
    salt: [u8; SALT_LEN],
}

impl SealingKey {
    pub(crate) fn generate(purpose: Purpose, password: &str) -> Result<Self> {
        ensure!(
            password.chars().count() >= 12,
            "password must contain at least 12 characters"
        );
        Self::derive(purpose, password, random_bytes()?)
    }

    fn derive(purpose: Purpose, password: &str, salt: [u8; SALT_LEN]) -> Result<Self> {
        ensure!(!password.is_empty(), "password must not be empty");
        let params = Params::new(MEMORY_KIB, ITERATIONS, PARALLELISM, Some(KEY_LEN))
            .map_err(|error| anyhow!("invalid Argon2id parameters: {error}"))?;
        let mut key = Zeroizing::new([0; KEY_LEN]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(password.as_bytes(), &salt, &mut key[..])
            .map_err(|error| anyhow!("failed to derive the encryption key: {error}"))?;
        Ok(Self { purpose, key, salt })
    }

    pub(crate) fn open(
        purpose: Purpose,
        password: &str,
        bytes: &[u8],
    ) -> Result<(Self, Zeroizing<Vec<u8>>)> {
        ensure!(
            bytes.len() as u64 <= MAX_BYTES,
            "encrypted file is too large"
        );
        let file: Envelope = serde_json::from_slice(bytes).context("invalid encrypted file")?;
        // Never let untrusted metadata select the cost of key derivation.
        ensure!(
            file.version == VERSION
                && file.cipher == CIPHER
                && file.kdf.algorithm == KDF
                && file.kdf.memory_kib == MEMORY_KIB
                && file.kdf.iterations == ITERATIONS
                && file.kdf.parallelism == PARALLELISM,
            "unsupported encryption parameters"
        );
        let salt = decode_fixed(&file.kdf.salt)?;
        let nonce = decode_fixed::<NONCE_LEN>(&file.nonce)?;
        let ciphertext = BASE64
            .decode(file.ciphertext.as_bytes())
            .context("invalid ciphertext")?;
        let key = Self::derive(purpose, password, salt)?;
        let plaintext = XChaCha20Poly1305::new((&*key.key).into())
            .decrypt(
                (&nonce).into(),
                Payload {
                    msg: &ciphertext,
                    aad: purpose.aad(),
                },
            )
            .map(Zeroizing::new)
            .map_err(|_| anyhow!("incorrect password or damaged encrypted data"))?;
        Ok((key, plaintext))
    }

    pub(crate) fn seal(&self, plaintext: &[u8]) -> Result<Vec<u8>> {
        ensure!(plaintext.len() as u64 <= MAX_BYTES, "payload is too large");
        let nonce = random_bytes::<NONCE_LEN>()?;
        let ciphertext = XChaCha20Poly1305::new((&*self.key).into())
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: plaintext,
                    aad: self.purpose.aad(),
                },
            )
            .map_err(|_| anyhow!("failed to encrypt data"))?;
        let file = Envelope {
            version: VERSION,
            kdf: KeyDerivation {
                algorithm: KDF.into(),
                memory_kib: MEMORY_KIB,
                iterations: ITERATIONS,
                parallelism: PARALLELISM,
                salt: BASE64.encode(&self.salt),
            },
            cipher: CIPHER.into(),
            nonce: BASE64.encode(&nonce),
            ciphertext: BASE64.encode(&ciphertext),
        };
        let bytes = serde_json::to_vec_pretty(&file)?;
        ensure!(
            bytes.len() as u64 <= MAX_BYTES,
            "encrypted file is too large"
        );
        Ok(bytes)
    }
}

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut buffer = [0; N];
    getrandom::fill(&mut buffer).context("failed to generate random bytes")?;
    Ok(buffer)
}

fn decode_fixed<const N: usize>(encoded: &str) -> Result<[u8; N]> {
    BASE64
        .decode(encoded.as_bytes())
        .context("invalid encryption parameter")?
        .try_into()
        .map_err(|_| anyhow!("invalid encryption parameter length"))
}

#[cfg(test)]
mod tests {
    use super::{Envelope, Purpose, SealingKey};

    #[test]
    fn identical_payloads_use_fresh_nonces_and_cannot_cross_purposes() {
        let password = "testing-only password";
        let key = SealingKey::generate(Purpose::Passkeys, password).unwrap();
        let first = key.seal(b"{}").unwrap();
        let second = key.seal(b"{}").unwrap();
        let a: Envelope = serde_json::from_slice(&first).unwrap();
        let b: Envelope = serde_json::from_slice(&second).unwrap();
        assert_ne!(a.nonce, b.nonce);
        assert_ne!(a.ciphertext, b.ciphertext);
        assert!(SealingKey::open(Purpose::TotpBackup, password, &first).is_err());
    }

    #[test]
    fn invalid_kdf_settings_are_rejected_before_decoding_payloads() {
        let invalid = br#"{
            "version": 1,
            "cipher": "xchacha20-poly1305",
            "kdf": {
                "algorithm": "argon2id", "memory_kib": 65536,
                "iterations": 4, "parallelism": 1, "salt": ""
            },
            "nonce": "", "ciphertext": ""
        }"#;
        let Err(error) = SealingKey::open(Purpose::Passkeys, "testing-only password", invalid)
        else {
            panic!("accepted an unsupported envelope");
        };
        assert_eq!(error.to_string(), "unsupported encryption parameters");
    }
}
