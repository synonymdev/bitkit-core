//! Swap keys derived from the wallet seed and a random per-swap index, so a swap can be rebuilt
//! from the seed and the index.
//!
//! The provider sees only public keys and the payment hash. Each key is
//! HMAC-SHA512(seed, domain || index), truncated to 32 bytes, under its own domain string, so
//! nothing here can collide with the seed's other keys, BIP85 ones included, or with each other.
//!
//! The index is 32 random bytes, so a restored wallet or a second device on the same seed never
//! repeats a preimage an earlier claim published. It is not secret: the wallet sends it to the
//! provider as the swap's `owner_ref`, which the provider keeps and lists back (`swap-list-v1`), so
//! a wallet restored from its seed reads the index and derives the keys again.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use bitcoin::hashes::{hmac, sha256, sha512, Hash, HashEngine};
use bitcoin::secp256k1::{Secp256k1, SecretKey};

use super::errors::PubkySwapError;

const IDENTITY_DOMAIN: &[u8] = b"bitkit/pubky-swaps/identity/v1";
const CLAIM_DOMAIN: &[u8] = b"bitkit/pubky-swaps/claim/v4/";
const PREIMAGE_DOMAIN: &[u8] = b"bitkit/pubky-swaps/preimage/v4/";
/// Marks an `owner_ref` this wallet wrote: the version of the key scheme, then the index in
/// unpadded base64url, 58 characters in all.
const OWNER_REF_PREFIX: &str = "bitkit-swap-v4:";

pub(crate) struct SwapKeys {
    pub claim_key: SecretKey,
    pub claim_pubkey: bitcoin::PublicKey,
    pub preimage: [u8; 32],
    pub payment_hash: [u8; 32],
}

fn seed(mnemonic: &str, passphrase: Option<&str>) -> Result<[u8; 64], PubkySwapError> {
    let mnemonic = bip39::Mnemonic::parse(mnemonic)
        .map_err(|e| PubkySwapError::invalid(format!("mnemonic: {e}")))?;
    Ok(mnemonic.to_seed(passphrase.unwrap_or("")))
}

fn derive(seed: &[u8; 64], domain: &[u8], suffix: &[u8]) -> [u8; 32] {
    let mut engine = hmac::HmacEngine::<sha512::Hash>::new(seed);
    engine.input(domain);
    engine.input(suffix);
    let out = hmac::Hmac::<sha512::Hash>::from_engine(engine).to_byte_array();
    let mut key = [0u8; 32];
    key.copy_from_slice(&out[..32]);
    key
}

/// The Ed25519 secret the wallet uses as its identity towards swap providers. It is not the
/// user's Pubky identity, so providers cannot link swaps to the user's profile.
pub(crate) fn identity_secret(
    mnemonic: &str,
    passphrase: Option<&str>,
) -> Result<[u8; 32], PubkySwapError> {
    Ok(derive(&seed(mnemonic, passphrase)?, IDENTITY_DOMAIN, &[]))
}

/// A fresh random index for a new swap's keys.
pub(crate) fn new_index() -> [u8; 32] {
    rand::random()
}

/// The `owner_ref` that carries `index` to the provider.
pub(crate) fn owner_ref(index: &[u8; 32]) -> String {
    format!("{OWNER_REF_PREFIX}{}", URL_SAFE_NO_PAD.encode(index))
}

/// The index in an `owner_ref` this wallet wrote, or `None` for anything else.
pub(crate) fn index_from_owner_ref(owner_ref: &str) -> Option<[u8; 32]> {
    URL_SAFE_NO_PAD
        .decode(owner_ref.strip_prefix(OWNER_REF_PREFIX)?)
        .ok()?
        .try_into()
        .ok()
}

pub(crate) fn swap_keys(
    mnemonic: &str,
    passphrase: Option<&str>,
    index: &[u8; 32],
) -> Result<SwapKeys, PubkySwapError> {
    let seed = seed(mnemonic, passphrase)?;
    let claim_key = SecretKey::from_slice(&derive(&seed, CLAIM_DOMAIN, index))
        .map_err(|e| PubkySwapError::invalid(format!("claim key: {e}")))?;
    let claim_pubkey = bitcoin::PublicKey::new(claim_key.public_key(&Secp256k1::new()));
    let preimage = derive(&seed, PREIMAGE_DOMAIN, index);
    let payment_hash = sha256::Hash::hash(&preimage).to_byte_array();
    Ok(SwapKeys {
        claim_key,
        claim_pubkey,
        preimage,
        payment_hash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MNEMONIC: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    #[test]
    fn keys_are_deterministic_and_distinct_per_index() {
        let a = swap_keys(MNEMONIC, None, &[0; 32]).unwrap();
        let again = swap_keys(MNEMONIC, None, &[0; 32]).unwrap();
        let b = swap_keys(MNEMONIC, None, &[1; 32]).unwrap();
        assert_eq!(a.claim_key, again.claim_key);
        assert_eq!(a.preimage, again.preimage);
        assert_ne!(a.claim_key, b.claim_key);
        assert_ne!(a.preimage, b.preimage);
        assert_ne!(a.preimage[..], a.claim_key.secret_bytes()[..]);
    }

    #[test]
    fn passphrase_changes_every_key() {
        let plain = swap_keys(MNEMONIC, None, &[0; 32]).unwrap();
        let with = swap_keys(MNEMONIC, Some("x"), &[0; 32]).unwrap();
        assert_ne!(plain.claim_key, with.claim_key);
        assert_ne!(
            identity_secret(MNEMONIC, None).unwrap(),
            identity_secret(MNEMONIC, Some("x")).unwrap()
        );
    }

    #[test]
    fn fresh_indexes_never_repeat_a_preimage() {
        let a = swap_keys(MNEMONIC, None, &new_index()).unwrap();
        let b = swap_keys(MNEMONIC, None, &new_index()).unwrap();
        assert_ne!(a.payment_hash, b.payment_hash);
    }

    #[test]
    fn the_index_round_trips_through_an_owner_ref_the_provider_keeps() {
        let index = new_index();
        let owner_ref = owner_ref(&index);
        assert!(swap_common::messages::owner_ref_is_valid(&owner_ref));
        assert_eq!(index_from_owner_ref(&owner_ref), Some(index));
        assert_eq!(owner_ref.len(), 58);
        assert_eq!(index_from_owner_ref("someone-else:00"), None);
        assert_eq!(index_from_owner_ref("bitkit-swap-v4:zz"), None);
    }
}
