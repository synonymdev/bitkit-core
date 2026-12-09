// The legacy pubkyauth:// flow still serves cookie sessions.
#![allow(deprecated)]

use once_cell::sync::OnceCell;
use pubky::deep_links::{DeepLink, GrantRelayChannel};
use pubky::{AuthFlowKind, Capabilities, PubkyCookieAuthFlow};
use tokio::sync::Mutex as TokioMutex;
use url::Url;

use super::client::get_pubky;
use super::errors::PubkyError;
use super::keys::keypair_from_hex;

static AUTH_FLOW: OnceCell<TokioMutex<Option<PubkyCookieAuthFlow>>> = OnceCell::new();

fn auth_flow_slot() -> &'static TokioMutex<Option<PubkyCookieAuthFlow>> {
    AUTH_FLOW.get_or_init(|| TokioMutex::new(None))
}

/// Start a Pubky auth flow and return the `pubkyauth://` deep-link URL.
pub async fn start_pubky_auth(caps: String) -> Result<String, PubkyError> {
    let capabilities =
        Capabilities::try_from(caps.as_str()).map_err(|e| PubkyError::InvalidCapabilities {
            reason: e.to_string(),
        })?;

    let mut guard = auth_flow_slot().lock().await;

    if guard.is_some() {
        return Err(PubkyError::AuthFailed {
            reason: "An auth flow is already in progress".into(),
        });
    }

    let flow = PubkyCookieAuthFlow::builder(&capabilities, AuthFlowKind::signin())
        .client(get_pubky()?.client().clone())
        .start()
        .map_err(|e| PubkyError::AuthFailed {
            reason: e.to_string(),
        })?;

    let url = flow.authorization_url().to_string();
    *guard = Some(flow);

    Ok(url)
}

/// Cancel an in-progress auth flow, freeing the slot for a new one.
pub async fn cancel_pubky_auth() -> Result<(), PubkyError> {
    let mut guard = auth_flow_slot().lock().await;
    guard.take().ok_or(PubkyError::NoActiveFlow)?;
    Ok(())
}

/// Await Ring approval and return the session secret (`"<pubkey_z32>:<cookie>"`).
pub async fn complete_pubky_auth() -> Result<String, PubkyError> {
    let flow = {
        let mut guard = auth_flow_slot().lock().await;
        guard.take().ok_or(PubkyError::NoActiveFlow)?
    };

    let session = flow
        .await_approval()
        .await
        .map_err(|e| PubkyError::AuthFailed {
            reason: e.to_string(),
        })?;

    super::session::export_cookie_secret(&session)
}

/// The type of a `pubkyauth://` deep-link flow.
#[derive(uniffi::Enum, Debug, Clone, PartialEq)]
pub enum PubkyAuthKind {
    Signin,
    Signup,
}

/// Details extracted from a `pubkyauth://` deep-link URL.
#[derive(uniffi::Record, Debug, Clone)]
pub struct PubkyAuthDetails {
    /// Whether this is a signin or signup flow.
    pub kind: PubkyAuthKind,
    /// Requested capabilities (e.g. `"/pub/pubky.app/:rw"`). Canonical text for grant URLs.
    pub capabilities: String,
    /// Relay URL used for the auth exchange.
    pub relay: String,
    /// Homeserver public key (z32-encoded). Present only for signup flows.
    pub homeserver: Option<String>,
    /// Signup token. Present only for signup flows.
    pub signup_token: Option<String>,
    /// Application that will own the grant. Present only for grant URLs.
    pub client_id: Option<String>,
}

/// Parse a `pubkyauth://` URL and return its details for UI display.
///
/// Grant URLs must use a shared-secret relay channel and name each parameter
/// once; legacy cookie URLs parse as before and carry no client ID.
pub fn parse_pubky_auth_url(auth_url: String) -> Result<PubkyAuthDetails, PubkyError> {
    let deep_link: DeepLink =
        auth_url
            .parse()
            .map_err(
                |e: pubky::deep_links::DeepLinkParseError| PubkyError::AuthFailed {
                    reason: e.to_string(),
                },
            )?;

    match deep_link {
        DeepLink::Signin(signin) => Ok(PubkyAuthDetails {
            kind: PubkyAuthKind::Signin,
            capabilities: signin.params().capabilities.to_string(),
            relay: signin.params().relay.to_string(),
            homeserver: None,
            signup_token: None,
            client_id: None,
        }),
        DeepLink::Signup(signup) => Ok(PubkyAuthDetails {
            kind: PubkyAuthKind::Signup,
            capabilities: signup.params().capabilities.to_string(),
            relay: signup.params().relay.to_string(),
            homeserver: Some(signup.params().homeserver.z32()),
            signup_token: signup.params().signup_token.clone(),
            client_id: None,
        }),
        DeepLink::SigninGrant(link) => {
            validate_unique_query_parameters(
                &auth_url,
                &["caps", "relay", "secret", "cid", "cpk"],
            )?;
            let params = link.params();
            validate_grant_relay_channel(params.relay_channel)?;
            Ok(PubkyAuthDetails {
                kind: PubkyAuthKind::Signin,
                capabilities: params.capabilities.clone().normalize().to_string(),
                relay: params.relay.to_string(),
                homeserver: None,
                signup_token: None,
                client_id: Some(params.client_id.to_string()),
            })
        }
        DeepLink::SignupGrant(link) => {
            validate_unique_query_parameters(
                &auth_url,
                &["caps", "relay", "secret", "hs", "st", "cid", "cpk"],
            )?;
            let params = link.params();
            validate_grant_relay_channel(params.relay_channel)?;
            Ok(PubkyAuthDetails {
                kind: PubkyAuthKind::Signup,
                capabilities: params.capabilities.clone().normalize().to_string(),
                relay: params.relay.to_string(),
                homeserver: Some(params.homeserver.z32()),
                signup_token: params.signup_token.clone(),
                client_id: Some(params.client_id.to_string()),
            })
        }
        DeepLink::DirectSignup(_) | DeepLink::SeedExport(_) => Err(PubkyError::AuthFailed {
            reason: "not a Pubky auth URL".to_string(),
        }),
    }
}

/// Approve a Pubky cookie auth request with the identity's key and post its
/// AuthToken to the relay. A grant request is refused with `InvalidInput`:
/// approve it with [`super::pubky_approve_grant_auth`], which checks its
/// client id and capabilities.
pub async fn approve_pubky_auth(
    auth_url: String,
    secret_key_hex: String,
) -> Result<(), PubkyError> {
    if let Ok(DeepLink::SigninGrant(_) | DeepLink::SignupGrant(_)) = auth_url.parse::<DeepLink>() {
        return Err(PubkyError::invalid(
            "approve a Pubky grant request with pubky_approve_grant_auth",
        ));
    }
    let kp = keypair_from_hex(&secret_key_hex)?;
    let signer = get_pubky()?.signer(kp);

    signer
        .approve_auth(&auth_url)
        .await
        .map_err(|e| PubkyError::AuthFailed {
            reason: e.to_string(),
        })
}

pub(super) fn validate_grant_relay_channel(channel: GrantRelayChannel) -> Result<(), PubkyError> {
    match channel {
        GrantRelayChannel::SharedSecret(_) => Ok(()),
        GrantRelayChannel::Hpke { .. } => Err(PubkyError::invalid(
            "only shared-secret Pubky grant auth URLs are supported",
        )),
    }
}

fn validate_unique_query_parameters(auth_url: &str, names: &[&str]) -> Result<(), PubkyError> {
    let url = Url::parse(auth_url)
        .map_err(|e| PubkyError::invalid(format!("invalid Pubky auth URL: {e}")))?;
    for name in names {
        if url.query_pairs().filter(|(key, _)| key == *name).count() > 1 {
            return Err(PubkyError::invalid(format!(
                "Pubky auth URL must not contain duplicate {name} parameters"
            )));
        }
    }
    Ok(())
}
