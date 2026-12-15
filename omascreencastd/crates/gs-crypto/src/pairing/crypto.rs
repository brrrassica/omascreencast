//! The byte-level pairing contract and the GameStream implementation.
//!
//! # The exchange (server generation 7+)
//!
//! The client picks a 16-byte salt and sends it with its certificate on the
//! first `/pair` request. Both sides derive the same AES-128 key:
//!
//! ```text
//! key = SHA-256(salt || pin)[0..16]        (gen 7+; SHA-1 for older servers)
//! ```
//!
//! The client then sends `AES-ECB(key, client_secret)`; the host answers with
//! `AES-ECB(key, server_proof || server_secret)` where
//!
//! ```text
//! server_proof = SHA-256(client_secret || server_cert_signature || server_secret)
//! ```
//!
//! and `server_cert_signature` is the signature field of the host certificate.
//! The client proves itself with a second, fresh secret:
//!
//! ```text
//! client_proof = SHA-256(server_secret || client_cert_signature || client_secret2)
//! ```
//!
//! sent encrypted under the same key, followed by
//! `client_secret2 || RSA-SHA256-sign(client_key, client_secret2)`.
//!
//! The PIN never travels: it only feeds the AES key, so a wrong PIN yields a
//! different key and the proofs do not verify.
//!
//! # Clean-room note
//!
//! Built on the public OpenSSL API and the observed wire behaviour of a real
//! Moonlight client. No GPL or `moonlight-common-c` source is consulted or
//! transcribed.

use openssl::hash::{MessageDigest, hash};
use openssl::pkey::{PKey, Private};
use openssl::sign::{Signer, Verifier};
use openssl::symm::{Cipher, Crypter, Mode};
use openssl::x509::X509;

use super::{PairingError, Pin};

/// Length of the derived key material.
///
/// Gen 7 derives a full SHA-256 digest; AES-128 uses its first 16 bytes.
pub const KEY_LEN: usize = 32;

/// The AES key length the challenge exchange actually uses.
const AES_KEY_LEN: usize = 16;

/// Length of the client and server secrets inside a challenge.
pub const SECRET_LEN: usize = 16;

/// Length of the random salt the client sends with its certificate.
pub const SALT_LEN: usize = 16;

/// The cryptographic operations a pairing handshake needs.
///
/// Implementors must be cheap to clone or share; the state machine holds one
/// for the lifetime of a session.
pub trait PairingCrypto: std::fmt::Debug + Send + Sync {
    /// Generate a fresh random salt for a session that has none.
    ///
    /// # Errors
    ///
    /// Returns [`PairingError::Crypto`] when the system entropy source fails.
    fn new_salt(&self) -> Result<Vec<u8>, PairingError>;

    /// Derive the pairing key from the operator's PIN and the client's salt.
    ///
    /// # Errors
    ///
    /// Returns [`PairingError::Crypto`] when hashing fails.
    fn derive_pin_key(&self, pin: &Pin, salt: &[u8]) -> Result<[u8; KEY_LEN], PairingError>;

    /// AES-128-ECB decrypt, no padding.
    ///
    /// # Errors
    ///
    /// Returns [`PairingError::Crypto`] for a bad key or a length that is not a
    /// whole number of AES blocks.
    fn decrypt(&self, key: &[u8; KEY_LEN], data: &[u8]) -> Result<Vec<u8>, PairingError>;

    /// AES-128-ECB encrypt, no padding.
    ///
    /// # Errors
    ///
    /// Returns [`PairingError::Crypto`] for a bad key or a length that is not a
    /// whole number of AES blocks.
    fn encrypt(&self, key: &[u8; KEY_LEN], data: &[u8]) -> Result<Vec<u8>, PairingError>;

    /// The proof the host sends: `SHA-256(client_secret || server_cert_sig || server_secret)`.
    ///
    /// # Errors
    ///
    /// Returns [`PairingError::Crypto`] when hashing fails.
    fn server_proof(
        &self,
        client_secret: &[u8],
        server_secret: &[u8],
    ) -> Result<Vec<u8>, PairingError>;

    /// The proof the client is expected to send:
    /// `SHA-256(server_secret || client_cert_sig || client_secret)`.
    ///
    /// # Errors
    ///
    /// Returns [`PairingError::Crypto`] when the client certificate cannot be
    /// parsed or hashing fails.
    fn client_proof(
        &self,
        client_certificate_der: &[u8],
        client_secret: &[u8],
        server_secret: &[u8],
    ) -> Result<Vec<u8>, PairingError>;

    /// RSA-SHA256 signature over the server secret with the host key.
    ///
    /// # Errors
    ///
    /// Returns [`PairingError::Crypto`] when signing fails.
    fn sign_server_secret(&self, server_secret: &[u8]) -> Result<Vec<u8>, PairingError>;

    /// Verify the client's RSA-SHA256 signature over its secret.
    fn verify_client_secret(
        &self,
        client_certificate_der: &[u8],
        client_secret: &[u8],
        signature: &[u8],
    ) -> bool;

    /// Constant-time comparison of two byte strings.
    ///
    /// The default implementation is constant-time with respect to content and
    /// is not meant to be overridden.
    fn proofs_match(&self, expected: &[u8], received: &[u8]) -> bool {
        if expected.len() != received.len() {
            return false;
        }
        let mut difference = 0u8;
        for (left, right) in expected.iter().zip(received) {
            difference |= left ^ right;
        }
        difference == 0
    }
}

/// The GameStream implementation, holding the host identity it must prove.
#[derive(Clone)]
pub struct GameStreamCrypto {
    /// The signature field of the host certificate.
    server_certificate_signature: Vec<u8>,
    key: PKey<Private>,
}

impl std::fmt::Debug for GameStreamCrypto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GameStreamCrypto")
            .field("key_bits", &self.key.bits())
            .finish_non_exhaustive()
    }
}

impl GameStreamCrypto {
    /// Build the crypto from the host's certificate and matching private key.
    #[must_use]
    pub fn new(certificate: &X509, key: &PKey<Private>) -> Self {
        Self {
            server_certificate_signature: certificate.signature().as_slice().to_vec(),
            key: key.clone(),
        }
    }

    fn sha256(data: &[u8]) -> Result<[u8; KEY_LEN], PairingError> {
        let digest = hash(MessageDigest::sha256(), data)
            .map_err(|error| PairingError::Crypto(error.to_string()))?;
        let bytes = digest.as_ref();
        if bytes.len() != KEY_LEN {
            return Err(PairingError::Crypto(String::from(
                "unexpected digest length",
            )));
        }
        let mut out = [0u8; KEY_LEN];
        out.copy_from_slice(bytes);
        Ok(out)
    }

    fn aes(key: &[u8; KEY_LEN], data: &[u8], mode: Mode) -> Result<Vec<u8>, PairingError> {
        let cipher = Cipher::aes_128_ecb();
        if data.len() % cipher.block_size() != 0 {
            return Err(PairingError::Crypto(String::from(
                "challenge is not a whole number of AES blocks",
            )));
        }
        let mut crypter = Crypter::new(cipher, mode, &key[..AES_KEY_LEN], None)
            .map_err(|error| PairingError::Crypto(error.to_string()))?;
        crypter.pad(false);
        let mut out = vec![0u8; data.len() + cipher.block_size()];
        let mut count = crypter
            .update(data, &mut out)
            .map_err(|error| PairingError::Crypto(error.to_string()))?;
        count += crypter
            .finalize(&mut out[count..])
            .map_err(|error| PairingError::Crypto(error.to_string()))?;
        out.truncate(count);
        Ok(out)
    }

    fn certificate_signature(certificate_der: &[u8]) -> Result<Vec<u8>, PairingError> {
        let certificate = X509::from_der(certificate_der)
            .map_err(|error| PairingError::Crypto(error.to_string()))?;
        Ok(certificate.signature().as_slice().to_vec())
    }
}

impl PairingCrypto for GameStreamCrypto {
    fn new_salt(&self) -> Result<Vec<u8>, PairingError> {
        let mut salt = vec![0u8; SALT_LEN];
        openssl::rand::rand_bytes(&mut salt)
            .map_err(|error| PairingError::Crypto(error.to_string()))?;
        Ok(salt)
    }

    fn derive_pin_key(&self, pin: &Pin, salt: &[u8]) -> Result<[u8; KEY_LEN], PairingError> {
        // `Pin::as_bytes` is the only way to reach the digits, so no other
        // module can accidentally derive a key from a redacted `Display`.
        let mut material = Vec::with_capacity(salt.len() + pin.as_bytes().len());
        material.extend_from_slice(salt);
        material.extend_from_slice(pin.as_bytes());
        Self::sha256(&material)
    }

    fn decrypt(&self, key: &[u8; KEY_LEN], data: &[u8]) -> Result<Vec<u8>, PairingError> {
        Self::aes(key, data, Mode::Decrypt)
    }

    fn encrypt(&self, key: &[u8; KEY_LEN], data: &[u8]) -> Result<Vec<u8>, PairingError> {
        Self::aes(key, data, Mode::Encrypt)
    }

    fn server_proof(
        &self,
        client_secret: &[u8],
        server_secret: &[u8],
    ) -> Result<Vec<u8>, PairingError> {
        let mut material = Vec::new();
        material.extend_from_slice(client_secret);
        material.extend_from_slice(&self.server_certificate_signature);
        material.extend_from_slice(server_secret);
        Ok(Self::sha256(&material)?.to_vec())
    }

    fn client_proof(
        &self,
        client_certificate_der: &[u8],
        client_secret: &[u8],
        server_secret: &[u8],
    ) -> Result<Vec<u8>, PairingError> {
        let client_signature = Self::certificate_signature(client_certificate_der)?;
        let mut material = Vec::new();
        material.extend_from_slice(server_secret);
        material.extend_from_slice(&client_signature);
        material.extend_from_slice(client_secret);
        Ok(Self::sha256(&material)?.to_vec())
    }

    fn sign_server_secret(&self, server_secret: &[u8]) -> Result<Vec<u8>, PairingError> {
        let mut signer = Signer::new(MessageDigest::sha256(), &self.key)
            .map_err(|error| PairingError::Crypto(error.to_string()))?;
        signer
            .update(server_secret)
            .map_err(|error| PairingError::Crypto(error.to_string()))?;
        signer
            .sign_to_vec()
            .map_err(|error| PairingError::Crypto(error.to_string()))
    }

    fn verify_client_secret(
        &self,
        client_certificate_der: &[u8],
        client_secret: &[u8],
        signature: &[u8],
    ) -> bool {
        let Ok(certificate) = X509::from_der(client_certificate_der) else {
            return false;
        };
        let Ok(public_key) = certificate.public_key() else {
            return false;
        };
        let Ok(mut verifier) = Verifier::new(MessageDigest::sha256(), &public_key) else {
            return false;
        };
        verifier.update(client_secret).is_ok() && verifier.verify(signature).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crypto() -> GameStreamCrypto {
        let identity = crate::Identity::generate("test-host").unwrap();
        GameStreamCrypto::new(identity.certificate(), identity.key())
    }

    #[test]
    fn salt_is_random_and_the_expected_length() {
        let crypto = crypto();
        let first = crypto.new_salt().unwrap();
        let second = crypto.new_salt().unwrap();
        assert_eq!(first.len(), SALT_LEN);
        assert_ne!(first, second, "two salts must not collide");
    }

    #[test]
    fn key_derivation_is_deterministic_and_pin_sensitive() {
        let crypto = crypto();
        let pin = Pin::parse("1234").unwrap();
        let other = Pin::parse("1235").unwrap();
        assert_eq!(
            crypto.derive_pin_key(&pin, b"fixed-salt").unwrap(),
            crypto.derive_pin_key(&pin, b"fixed-salt").unwrap()
        );
        assert_ne!(
            crypto.derive_pin_key(&pin, b"fixed-salt").unwrap(),
            crypto.derive_pin_key(&other, b"fixed-salt").unwrap()
        );
    }

    #[test]
    fn the_key_is_sha256_of_salt_then_pin() {
        let crypto = crypto();
        let pin = Pin::parse("4321").unwrap();
        let salt = b"0123456789abcdef";
        let expected = GameStreamCrypto::sha256(b"0123456789abcdef4321").unwrap();
        assert_eq!(crypto.derive_pin_key(&pin, salt).unwrap(), expected);
    }

    #[test]
    fn encrypt_and_decrypt_round_trip() {
        let crypto = crypto();
        let key = crypto
            .derive_pin_key(&Pin::parse("1234").unwrap(), b"salt")
            .unwrap();
        let plaintext = b"0123456789abcdef";
        let ciphertext = crypto.encrypt(&key, plaintext).unwrap();
        assert_eq!(ciphertext.len(), plaintext.len());
        assert_ne!(ciphertext, plaintext);
        assert_eq!(crypto.decrypt(&key, &ciphertext).unwrap(), plaintext);
    }

    #[test]
    fn a_partial_block_is_refused() {
        let crypto = crypto();
        let key = [0u8; KEY_LEN];
        assert!(crypto.encrypt(&key, b"short").is_err());
    }

    #[test]
    fn the_client_signature_verifies_only_against_its_own_certificate() {
        let crypto = crypto();
        let client = crate::Identity::generate("client").unwrap();
        let secret = b"0123456789abcdef";
        let mut signer = Signer::new(MessageDigest::sha256(), client.key()).unwrap();
        signer.update(secret).unwrap();
        let signature = signer.sign_to_vec().unwrap();
        assert!(crypto.verify_client_secret(
            &client.certificate_der().unwrap(),
            secret,
            &signature
        ));
        assert!(!crypto.verify_client_secret(
            &client.certificate_der().unwrap(),
            b"another-secret!",
            &signature
        ));
        let other = crate::Identity::generate("other").unwrap();
        assert!(!crypto.verify_client_secret(
            &other.certificate_der().unwrap(),
            secret,
            &signature
        ));
    }

    #[test]
    fn the_servers_secret_signature_verifies_with_the_host_certificate() {
        let identity = crate::Identity::generate("test-host").unwrap();
        let crypto = GameStreamCrypto::new(identity.certificate(), identity.key());
        let secret = b"0123456789abcdef";
        let signature = crypto.sign_server_secret(secret).unwrap();
        let public_key = identity.certificate().public_key().unwrap();
        let mut verifier = Verifier::new(MessageDigest::sha256(), &public_key).unwrap();
        verifier.update(secret).unwrap();
        assert!(verifier.verify(&signature).unwrap());
    }
}
