//! Signed companion claims delivered with a Pubky auth approval, ported from
//! Paykit v0.1 (`paykit-sdk/src/pubky_session/companion_claim.rs`, spec
//! `specs/pubky-auth-companion-claims.md` in paykit-rs).

use std::fmt;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use crypto_secretbox::aead::{Aead, AeadCore, KeyInit, OsRng};
use crypto_secretbox::XSalsa20Poly1305;
use pubky::deep_links::{DeepLink, GrantRelayChannel};
use pubky::errors::RequestError;
use pubky::{HttpRelayInboxChannel, Keypair, PubkyHttpClient};
use sha2::{Digest, Sha256};
use url::Url;
use zeroize::Zeroizing;

use super::auth::parse_pubky_auth_url;
use super::client::get_pubky;
use super::grant::{approve_checked_auth, check_auth_approval, parse_client_id};
use super::keys::keypair_from_hex;

const ED25519_SIGNATURE_LEN: usize = 64;
const MAX_QUERY_PARAMETER_LEN: usize = 64;
const MAX_CLAIM_TYPE_LEN: usize = 128;
/// Largest request body an HTTP relay takes (`http-relay`'s default limit).
const MAX_RELAY_BODY_LEN: usize = 2048;
/// XSalsa20 nonce and Poly1305 tag that encryption adds to a message.
const ENCRYPTION_OVERHEAD: usize = 24 + 16;
/// Largest message [`pubky_deliver_companion_message`] delivers.
pub(super) const MAX_COMPANION_MESSAGE_LEN: usize = MAX_RELAY_BODY_LEN - ENCRYPTION_OVERHEAD;

/// App-defined data delivered with one Pubky auth approval.
///
/// The app owns the payload schema. bitkit-core validates the request, signs
/// the payload bound to it, encrypts it, delivers it to the relay and then
/// approves the grant.
#[derive(uniffi::Record, Clone, PartialEq, Eq)]
pub struct PubkyAuthCompanionClaim {
    /// Auth URL query parameter that announces the claim.
    pub query_parameter: String,
    /// Claim type used for URL validation and relay channel derivation.
    pub claim_type: String,
    /// App-defined unsigned bytes the identity signs. Do not log.
    pub unsigned_payload: Vec<u8>,
}

impl fmt::Debug for PubkyAuthCompanionClaim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PubkyAuthCompanionClaim")
            .field("query_parameter", &self.query_parameter)
            .field("claim_type", &self.claim_type)
            .field(
                "unsigned_payload",
                &format_args!("<redacted:{} bytes>", self.unsigned_payload.len()),
            )
            .finish()
    }
}

/// Failure while delivering a companion claim or approving Pubky auth with one.
#[derive(uniffi::Error, thiserror::Error, Debug, Clone)]
#[non_exhaustive]
pub enum PubkyCompanionClaimError {
    /// The URL, claim type, secret, relay or capabilities are invalid, or a
    /// signup request's homeserver was refused or could not be checked.
    /// Nothing was delivered.
    #[error("invalid Pubky Auth companion request: {reason}")]
    InvalidAuthUrl { reason: String },
    /// The companion claim description is invalid.
    #[error("invalid Pubky Auth companion claim: {reason}")]
    InvalidClaim { reason: String },
    /// The identity secret key is invalid.
    #[error("invalid local Pubky secret key: {reason}")]
    InvalidLocalSecretKey { reason: String },
    /// Encryption failed before relay delivery.
    #[error("companion claim encryption failed: {reason}")]
    EncryptionFailure { reason: String },
    /// The encrypted claim could not be delivered to its relay channel.
    #[error("companion claim relay delivery failed: {reason}")]
    RelayDeliveryFailure { reason: String },
    /// The grant approval failed after the claim was delivered.
    #[error("Pubky Auth approval failed after companion delivery: {reason}")]
    AuthorizationFailure { reason: String },
}

/// Deliver a signed app-defined claim, then approve a Pubky grant auth URL.
///
/// The URL must carry exactly one `claim.query_parameter` whose value is
/// `claim.claim_type`, request exactly `expected_capabilities`, belong to
/// `client_id` and use a shared-secret relay channel. A signup URL follows the
/// homeserver rules of [`super::pubky_approve_grant_auth`], checked before the
/// claim leaves the device. The claim is delivered before the grant, so a
/// delivery failure leaves the requester unauthorized.
pub async fn pubky_approve_auth_with_companion_claim(
    auth_url: String,
    expected_capabilities: String,
    client_id: String,
    secret_key_hex: String,
    claim: PubkyAuthCompanionClaim,
) -> Result<(), PubkyCompanionClaimError> {
    let auth_url = Zeroizing::new(auth_url);
    let keypair = keypair_from_hex(&secret_key_hex).map_err(|e| {
        PubkyCompanionClaimError::InvalidLocalSecretKey {
            reason: e.to_string(),
        }
    })?;
    validate_claim_names(&claim.query_parameter, &claim.claim_type)?;
    let client_id = parse_client_id(&client_id).map_err(invalid_auth_url)?;
    let request = parse_companion_request(&auth_url, &claim.query_parameter, &claim.claim_type)?;
    let pubky = get_pubky().map_err(invalid_auth_url)?;
    let signer = pubky.signer(keypair.clone());
    // A request that approval would refuse must not receive the signed claim.
    let signup = check_auth_approval(&auth_url, &expected_capabilities, &client_id, &signer)
        .await
        .map_err(invalid_auth_url)?;
    let signed = encode_signed_claim(&claim, &request.secret, &keypair);
    deliver_claim(pubky.client(), &request, &claim.claim_type, &signed).await?;
    approve_checked_auth(&signer, &auth_url, signup)
        .await
        .map_err(|e| PubkyCompanionClaimError::AuthorizationFailure {
            reason: e.to_string(),
        })
}

/// Deliver an already signed message over the companion claim channel of a
/// Pubky grant auth URL. Approves nothing and needs no identity key.
///
/// The URL must carry exactly one `query_parameter` whose value is
/// `claim_type`, and use a shared-secret relay channel. The channel and the
/// encryption are those of [`pubky_approve_auth_with_companion_claim`].
/// `message` is opaque: it is sent as given, and must hold 1 to 2,008 bytes,
/// what fits an HTTP relay's 2,048-byte limit once encrypted
/// ([`PubkyCompanionClaimError::InvalidClaim`] otherwise). After
/// [`PubkyCompanionClaimError::RelayDeliveryFailure`] the message may still
/// have arrived; every other error means that nothing was sent.
pub async fn pubky_deliver_companion_message(
    auth_url: String,
    query_parameter: String,
    claim_type: String,
    message: Vec<u8>,
) -> Result<(), PubkyCompanionClaimError> {
    let auth_url = Zeroizing::new(auth_url);
    validate_claim_names(&query_parameter, &claim_type)?;
    if message.is_empty() || message.len() > MAX_COMPANION_MESSAGE_LEN {
        return Err(PubkyCompanionClaimError::InvalidClaim {
            reason: format!(
                "companion message must hold 1 to {MAX_COMPANION_MESSAGE_LEN} bytes, not {}",
                message.len()
            ),
        });
    }
    // Approval refuses a URL that repeats a parameter, so it gets no message.
    parse_pubky_auth_url(auth_url.to_string()).map_err(invalid_auth_url)?;
    let request = parse_companion_request(&auth_url, &query_parameter, &claim_type)?;
    let pubky = get_pubky().map_err(invalid_auth_url)?;
    deliver_claim(pubky.client(), &request, &claim_type, &message).await
}

/// Encrypt `plaintext` and post it to the claim's relay channel.
async fn deliver_claim(
    client: &PubkyHttpClient,
    request: &CompanionRequest,
    claim_type: &str,
    plaintext: &[u8],
) -> Result<(), PubkyCompanionClaimError> {
    let encrypted = encrypt_claim(plaintext, &request.secret)?;
    let channel = HttpRelayInboxChannel::new(
        request.relay.clone(),
        derive_channel_id(claim_type, &request.secret),
    )
    .map_err(invalid_auth_url)?;
    channel
        .produce(client, &encrypted)
        .await
        .map_err(relay_delivery_failure)
}

pub(super) struct CompanionRequest {
    pub(super) relay: Url,
    pub(super) secret: Zeroizing<[u8; 32]>,
}

pub(super) fn parse_companion_request(
    auth_url: &str,
    query_parameter: &str,
    expected_claim_type: &str,
) -> Result<CompanionRequest, PubkyCompanionClaimError> {
    let url = Url::parse(auth_url).map_err(invalid_auth_url)?;
    if url.scheme() != "pubkyauth" {
        return Err(invalid_auth_url("URL scheme must be pubkyauth"));
    }
    let deep_link: DeepLink = auth_url.parse().map_err(invalid_auth_url)?;
    let (relay, channel) = match deep_link {
        DeepLink::SigninGrant(link) => (link.params().relay.clone(), link.params().relay_channel),
        DeepLink::SignupGrant(link) => (link.params().relay.clone(), link.params().relay_channel),
        _ => {
            return Err(invalid_auth_url(
                "only Pubky grant auth URLs can carry companion claims",
            ))
        }
    };
    let GrantRelayChannel::SharedSecret(secret) = channel else {
        return Err(invalid_auth_url(
            "companion claims require a shared-secret relay channel",
        ));
    };
    let claim_type = unique_query_value(&url, query_parameter)?;
    if claim_type != expected_claim_type {
        return Err(invalid_auth_url(format!(
            "{query_parameter} query parameter does not match the supplied claim type"
        )));
    }
    if !matches!(relay.scheme(), "http" | "https") || relay.host_str().is_none() {
        return Err(invalid_auth_url(
            "relay URL must be an absolute HTTP(S) URL",
        ));
    }
    Ok(CompanionRequest {
        relay,
        secret: Zeroizing::new(secret),
    })
}

fn validate_claim_names(
    query_parameter: &str,
    claim_type: &str,
) -> Result<(), PubkyCompanionClaimError> {
    validate_identifier(
        query_parameter,
        "companion query parameter",
        MAX_QUERY_PARAMETER_LEN,
    )?;
    validate_identifier(claim_type, "companion claim type", MAX_CLAIM_TYPE_LEN)
}

fn validate_identifier(
    value: &str,
    label: &str,
    max_len: usize,
) -> Result<(), PubkyCompanionClaimError> {
    let invalid = |reason: String| PubkyCompanionClaimError::InvalidClaim { reason };
    if value.is_empty() {
        return Err(invalid(format!("{label} must not be empty")));
    }
    if value.len() > max_len {
        return Err(invalid(format!("{label} must not exceed {max_len} bytes")));
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(invalid(format!(
            "{label} may contain only ASCII letters, digits, hyphens, underscores, and dots"
        )));
    }
    Ok(())
}

fn unique_query_value(url: &Url, name: &str) -> Result<String, PubkyCompanionClaimError> {
    let mut value = None;
    for (key, query_value) in url.query_pairs() {
        if key != name {
            continue;
        }
        if value.is_some() {
            return Err(invalid_auth_url(format!(
                "duplicate {name} query parameter"
            )));
        }
        value = Some(query_value.into_owned());
    }
    let value = value.ok_or_else(|| invalid_auth_url(format!("missing {name} query parameter")))?;
    if value.is_empty() {
        return Err(invalid_auth_url(format!("empty {name} query parameter")));
    }
    Ok(value)
}

/// `payload || ed25519(query_parameter|claim_type| || sha256(auth secret) || payload)`.
pub(super) fn encode_signed_claim(
    claim: &PubkyAuthCompanionClaim,
    auth_secret: &[u8; 32],
    keypair: &Keypair,
) -> Vec<u8> {
    let domain = format!("{}|{}|", claim.query_parameter, claim.claim_type);
    let secret_hash = Sha256::digest(auth_secret);
    let mut signable =
        Vec::with_capacity(domain.len() + secret_hash.len() + claim.unsigned_payload.len());
    signable.extend_from_slice(domain.as_bytes());
    signable.extend_from_slice(&secret_hash);
    signable.extend_from_slice(&claim.unsigned_payload);

    let signature = keypair.sign(&signable);
    let mut signed = Vec::with_capacity(claim.unsigned_payload.len() + ED25519_SIGNATURE_LEN);
    signed.extend_from_slice(&claim.unsigned_payload);
    signed.extend_from_slice(&signature.to_bytes());
    signed
}

pub(super) fn derive_channel_id(claim_type: &str, secret: &[u8; 32]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(claim_type.as_bytes());
    hasher.update(b"|");
    hasher.update(secret);
    URL_SAFE_NO_PAD.encode(hasher.finalize().as_bytes())
}

fn encrypt_claim(plaintext: &[u8], secret: &[u8; 32]) -> Result<Vec<u8>, PubkyCompanionClaimError> {
    let cipher = XSalsa20Poly1305::new(secret.into());
    let nonce = XSalsa20Poly1305::generate_nonce(&mut OsRng);
    let ciphertext = cipher.encrypt(&nonce, plaintext).map_err(|e| {
        PubkyCompanionClaimError::EncryptionFailure {
            reason: e.to_string(),
        }
    })?;
    let mut encrypted = Vec::with_capacity(nonce.len() + ciphertext.len());
    encrypted.extend_from_slice(&nonce);
    encrypted.extend_from_slice(&ciphertext);
    Ok(encrypted)
}

fn invalid_auth_url(reason: impl fmt::Display) -> PubkyCompanionClaimError {
    PubkyCompanionClaimError::InvalidAuthUrl {
        reason: reason.to_string(),
    }
}

fn relay_delivery_failure(error: pubky::Error) -> PubkyCompanionClaimError {
    let reason = match error {
        pubky::Error::Request(RequestError::Server { status, .. }) => {
            format!("relay returned HTTP status {}", status.as_u16())
        }
        pubky::Error::Request(RequestError::Transport(_)) => "relay HTTP transport failed".into(),
        _ => "relay request failed".into(),
    };
    PubkyCompanionClaimError::RelayDeliveryFailure { reason }
}
