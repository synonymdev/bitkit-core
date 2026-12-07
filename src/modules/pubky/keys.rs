use bip39::{Language, Mnemonic};
use bitcoin::hashes::{hmac, sha256, Hash, HashEngine};
use pubky::{Keypair, PublicKey};
use zeroize::Zeroizing;

use super::errors::PubkyError;

const PUBKY_APP_KEY_PREFIX: &str = "pubky";
const PUBKY_PUBLIC_KEY_Z32_LEN: usize = 52;

/// Reconstruct a [`Keypair`] from a hex-encoded 32-byte secret key.
pub(super) fn keypair_from_hex(secret_key_hex: &str) -> Result<Keypair, PubkyError> {
    let mut secret = Zeroizing::new([0u8; 32]);
    hex::decode_to_slice(secret_key_hex, secret.as_mut()).map_err(|_| {
        // The hex error names the offending character; the input is a secret.
        let reason = if secret_key_hex.len() != 64 {
            format!(
                "expected 32 bytes, got {} hex characters",
                secret_key_hex.len()
            )
        } else {
            "secret key hex contains an invalid character".to_string()
        };
        PubkyError::KeyError { reason }
    })?;
    Ok(Keypair::from_secret(&secret))
}

/// Derive a Pubky Ed25519 secret key from a BIP39 seed using HMAC-SHA256.
///
/// This is not the key Bitkit uses for its Pubky identity: use
/// [`pubky_secret_key_from_mnemonic`] for that.
pub fn derive_pubky_secret_key(seed: Vec<u8>) -> Result<String, PubkyError> {
    if seed.len() != 64 {
        return Err(PubkyError::KeyError {
            reason: format!("expected 64-byte BIP39 seed, got {}", seed.len()),
        });
    }

    let mut engine = hmac::HmacEngine::<sha256::Hash>::new(b"paykit/pubky");
    engine.input(&seed);
    let result = hmac::Hmac::<sha256::Hash>::from_engine(engine);

    Ok(hex::encode(result.to_byte_array()))
}

/// Derive the wallet's Pubky identity secret key from its BIP39 English mnemonic.
///
/// The key is the first 32 bytes of the BIP39 seed of `mnemonic_phrase` with an
/// empty passphrase, as in Pubky Ring and Paykit v0.1, so a wallet keeps the
/// Pubky identity it had. A wallet passphrase is never applied. Returns the
/// key as hex.
pub fn pubky_secret_key_from_mnemonic(mnemonic_phrase: String) -> Result<String, PubkyError> {
    let mnemonic_phrase = Zeroizing::new(mnemonic_phrase);
    let mnemonic =
        Mnemonic::parse_in(Language::English, mnemonic_phrase.as_str()).map_err(|_| {
            PubkyError::KeyError {
                reason: "invalid BIP39 mnemonic phrase".into(),
            }
        })?;
    let seed = Zeroizing::new(mnemonic.to_seed(""));
    Ok(hex::encode(&seed[..32]))
}

/// Derive the z32-encoded public key from a hex-encoded secret key.
pub fn pubky_public_key_from_secret(secret_key_hex: String) -> Result<String, PubkyError> {
    let kp = keypair_from_hex(&secret_key_hex)?;
    Ok(kp.public_key().z32())
}

/// Parse raw z32 or `pubky`-prefixed public-key text.
pub(crate) fn parse_public_key(value: &str) -> Result<PublicKey, PubkyError> {
    let value = value.trim();
    let raw = value
        .strip_prefix(PUBKY_APP_KEY_PREFIX)
        .filter(|_| value.len() == PUBKY_APP_KEY_PREFIX.len() + PUBKY_PUBLIC_KEY_Z32_LEN)
        .unwrap_or(value);
    PublicKey::try_from_z32(raw).map_err(|_| PubkyError::KeyError {
        reason: "invalid Pubky public key".into(),
    })
}

/// Normalize raw z32 or `pubky...` public-key text to `pubky`-prefixed form.
pub fn normalize_pubky_public_key(value: String) -> Result<String, PubkyError> {
    Ok(format!(
        "{PUBKY_APP_KEY_PREFIX}{}",
        parse_public_key(&value)?.z32()
    ))
}

/// Normalize raw z32 or `pubky...` public-key text to raw z32 form.
pub fn raw_pubky_public_key(value: String) -> Result<String, PubkyError> {
    Ok(parse_public_key(&value)?.z32())
}

/// Shorten a public key to `pubky` plus its first and last six characters, for logs.
pub fn redacted_pubky_public_key(value: String) -> Result<String, PubkyError> {
    let app_key = normalize_pubky_public_key(value)?;
    let prefix = &app_key[..PUBKY_APP_KEY_PREFIX.len() + 6];
    let suffix = &app_key[app_key.len() - 6..];
    Ok(format!("{prefix}...{suffix}"))
}

/// Return the 32 raw bytes of a z32 or `pubky...` public key.
pub fn pubky_public_key_to_bytes(value: String) -> Result<Vec<u8>, PubkyError> {
    Ok(parse_public_key(&value)?.as_bytes().to_vec())
}

/// Return the raw z32 public key for 32 public-key bytes.
pub fn pubky_public_key_from_bytes(bytes: Vec<u8>) -> Result<String, PubkyError> {
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|v: Vec<u8>| PubkyError::KeyError {
            reason: format!("expected 32 bytes, got {}", v.len()),
        })?;
    pubky::pkarr::PublicKey::try_from(&bytes)
        .map(|key| PublicKey::from(key).z32())
        .map_err(|_| PubkyError::KeyError {
            reason: "invalid Pubky public key".into(),
        })
}
