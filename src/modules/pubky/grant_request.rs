//! Grant auth requests the app creates and a signer (Pubky Ring, or the app
//! itself) approves, for Paykit v0.2 enrollment, which binds its app request
//! to this auth request's client id, client key, capabilities and secret.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use once_cell::sync::Lazy;
use pubky::deep_links::GrantApprovalFormat;
use pubky::{AuthFlowKind, Keypair, PubkyGrantAuthFlow};
use rand::RngCore;
use tokio::sync::{Mutex as TokioMutex, Notify};
use zeroize::Zeroizing;

use super::client::{auth_relay_url, get_pubky};
use super::errors::{describe, retryable_or_identity, PubkyError};
use super::grant::{
    grant_result, parse_client_id, parse_grant_capabilities, same_permissions,
    session_capabilities, validate_grant_client, PubkyGrantSession,
};
use super::keys::keypair_from_hex;

const MAX_AWAIT_SECS: u64 = 600;

static REQUESTS: Lazy<TokioMutex<HashMap<String, Request>>> =
    Lazy::new(|| TokioMutex::new(HashMap::new()));

struct Request {
    /// What the caller got back, returned again when the same request starts again.
    info: PubkyGrantAuthRequest,
    capabilities: pubky::Capabilities,
    cancel: Arc<Notify>,
    /// `None` once an await took the flow.
    pending: Option<PendingFlow>,
}

struct PendingFlow {
    flow: PubkyGrantAuthFlow,
    client_id: pubky::ClientId,
    capabilities: pubky::Capabilities,
    /// Inbox URL of the relay the flow polls, to tell its failures from later ones.
    relay: Option<url::Url>,
}

/// Drop `request`, stopping its relay poll or the await that holds it.
fn end(request: Request) {
    request.cancel.notify_one();
}

/// A started grant auth request.
///
/// Store `client_secret_key` and `auth_secret` (both secret) to start the same
/// request again after a restart, so an approval the signer sent meanwhile
/// still arrives, as long as no earlier await received it.
#[derive(uniffi::Record, Clone)]
pub struct PubkyGrantAuthRequest {
    /// Handle for [`pubky_await_grant_auth`] and [`pubky_cancel_grant_auth`].
    pub request_id: String,
    /// The `pubkyauth://` URL to hand to the signer.
    pub auth_url: String,
    /// The client id (`cid`) the URL carries.
    pub client_id: String,
    /// The 32-byte client public key (`cpk`) the grant is bound to.
    pub client_key: Vec<u8>,
    /// The client secret key behind `client_key`, hex.
    pub client_secret_key: String,
    /// The request's 32-byte relay secret.
    pub auth_secret: Vec<u8>,
    /// Capabilities exactly as the URL carries them.
    pub capabilities: String,
}

impl fmt::Debug for PubkyGrantAuthRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PubkyGrantAuthRequest")
            .field("request_id", &self.request_id)
            .field("client_id", &self.client_id)
            .field("capabilities", &self.capabilities)
            .finish_non_exhaustive()
    }
}

/// Start a grant auth request for `capabilities` under `client_id`.
///
/// Pass the `client_secret_key` and `auth_secret` of an earlier request to
/// start that same request again, for example after the app restarted while
/// the signer was open; leave both `None` for a new one. While that request is
/// still open in this process, it is returned as is, with its `request_id`.
pub async fn pubky_start_grant_auth(
    capabilities: String,
    client_id: String,
    client_secret_key: Option<String>,
    auth_secret: Option<Vec<u8>>,
) -> Result<PubkyGrantAuthRequest, PubkyError> {
    let caps = parse_grant_capabilities(&capabilities)?;
    let cid = parse_client_id(&client_id)?;
    let keypair = match (&client_secret_key, &auth_secret) {
        (Some(key), Some(_)) => keypair_from_hex(key)?,
        (None, None) => Keypair::random(),
        _ => {
            return Err(PubkyError::invalid(
                "pass both client_secret_key and auth_secret, or neither",
            ))
        }
    };
    let secret: Zeroizing<[u8; 32]> = match auth_secret {
        Some(bytes) => Zeroizing::new(
            bytes
                .try_into()
                .map_err(|_| PubkyError::invalid("auth_secret must be 32 bytes"))?,
        ),
        None => {
            let mut bytes = Zeroizing::new([0u8; 32]);
            rand::thread_rng().fill_bytes(bytes.as_mut());
            bytes
        }
    };

    let relay = auth_relay_url()?;
    let mut requests = REQUESTS.lock().await;
    // Starting the same request twice would poll the relay twice, and the
    // poll that loses the approval's only copy would wait in vain.
    let client_key = keypair.public_key().as_bytes().to_vec();
    if let Some(open) = requests
        .values()
        .find(|r| r.info.auth_secret.as_slice() == secret.as_slice())
    {
        let same = open.info.client_key == client_key
            && open.info.client_id == cid.to_string()
            && same_permissions(&open.capabilities, &caps);
        if !same {
            return Err(PubkyError::invalid(
                "another open Pubky auth request uses this auth_secret",
            ));
        }
        return Ok(open.info.clone());
    }

    let mut builder = PubkyGrantAuthFlow::builder(&caps, AuthFlowKind::signin(), cid.clone())
        .approval_format(GrantApprovalFormat::BareGrant)
        .client(get_pubky()?.client().clone())
        .client_keypair(keypair.clone())
        .client_secret(*secret);
    let relay = match relay {
        Some(relay) => {
            builder = builder.relay(relay.clone());
            Some(relay)
        }
        None => url::Url::parse(pubky::DEFAULT_HTTP_RELAY_INBOX).ok(),
    };
    let flow = builder
        .start()
        .map_err(|e| PubkyError::identity(describe("start Pubky auth flow", &e)))?;

    let mut id = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut id);
    let request_id = hex::encode(id);
    let request = PubkyGrantAuthRequest {
        request_id: request_id.clone(),
        auth_url: flow.authorization_url().to_string(),
        client_id: cid.to_string(),
        client_key,
        client_secret_key: hex::encode(keypair.secret_key()),
        auth_secret: secret.to_vec(),
        capabilities: caps.to_string(),
    };
    requests.insert(
        request_id,
        Request {
            info: request.clone(),
            capabilities: caps.clone(),
            cancel: Arc::new(Notify::new()),
            pending: Some(PendingFlow {
                flow,
                client_id: cid,
                capabilities: caps,
                relay,
            }),
        },
    );
    Ok(request)
}

/// Wait up to `timeout_secs` (1 to 600) for the signer's approval of a started
/// request, and return its grant session, which later calls use by its secret.
///
/// The request ends either way. On [`PubkyError::Transport`] no approval was
/// received (the wait timed out or the relay poll failed): start the request
/// again with the same `client_secret_key` and `auth_secret` to keep waiting.
/// Once an approval is received the relay no longer holds it, so a failure
/// after that is [`PubkyError::AuthFailed`]: start a new request, which the
/// signer approves again.
pub async fn pubky_await_grant_auth(
    request_id: String,
    timeout_secs: u64,
) -> Result<PubkyGrantSession, PubkyError> {
    if timeout_secs == 0 || timeout_secs > MAX_AWAIT_SECS {
        return Err(PubkyError::invalid(format!(
            "timeout_secs must be 1 to {MAX_AWAIT_SECS}"
        )));
    }
    let (pending, cancel) = {
        let mut requests = REQUESTS.lock().await;
        let request = requests
            .get_mut(&request_id)
            .ok_or_else(|| PubkyError::invalid("no started Pubky auth request with this id"))?;
        let pending = request
            .pending
            .take()
            .ok_or_else(|| PubkyError::invalid("this Pubky auth request is already awaited"))?;
        (pending, request.cancel.clone())
    };
    let result = tokio::select! {
        result = tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            pending.flow.await_approval(),
        ) => Some(result),
        () = cancel.notified() => None,
    };
    REQUESTS.lock().await.remove(&request_id);
    let session = result
        .ok_or_else(|| PubkyError::refused("Pubky auth request was cancelled"))?
        .map_err(|_| PubkyError::transport("Pubky auth request was not approved in time"))?
        .map_err(|e| {
            if is_relay_failure(&e, pending.relay.as_ref()) {
                retryable_or_identity("poll the Pubky auth relay", e)
            } else {
                PubkyError::AuthFailed {
                    reason: describe(
                        "complete the received Pubky approval; start a new request",
                        &e,
                    ),
                }
            }
        })?;
    // SECURITY: the signer chose what to grant; take only exactly what was asked.
    let held = session_capabilities(&session);
    if !same_permissions(&held, &pending.capabilities) {
        return Err(PubkyError::identity(format!(
            "Pubky session capabilities `{held}` did not match requested `{}`",
            pending.capabilities
        )));
    }
    validate_grant_client(&session, &pending.client_id).await?;
    grant_result(session, &pending.client_id, held).await
}

/// Whether `err` came from polling the relay, so no approval was received.
///
/// pubky 0.16.2 acknowledges (deletes) the relay message as soon as it polls
/// it, before the exchange with the homeserver; only an HTTP failure on the
/// relay itself, or the relay channel expiring, leaves the approval unread.
fn is_relay_failure(err: &pubky::Error, relay: Option<&url::Url>) -> bool {
    match err {
        pubky::Error::Request(pubky::errors::RequestError::Transport(e)) => {
            matches!((e.url(), relay), (Some(url), Some(relay)) if is_under_relay(url, relay))
        }
        pubky::Error::Authentication(pubky::errors::AuthError::RequestExpired) => true,
        _ => false,
    }
}

/// Whether `url` is on the relay's origin and under its inbox path. The host
/// alone is not enough: a local testnet serves the relay and the homeserver
/// from one host.
pub(super) fn is_under_relay(url: &url::Url, relay: &url::Url) -> bool {
    url.scheme() == relay.scheme()
        && url.host_str() == relay.host_str()
        && url.port_or_known_default() == relay.port_or_known_default()
        && url
            .path()
            .strip_prefix(relay.path().trim_end_matches('/'))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// End a started request, including one an await is waiting on (that await
/// returns [`PubkyError::Refused`]). Returns whether it was still open.
pub async fn pubky_cancel_grant_auth(request_id: String) -> bool {
    match REQUESTS.lock().await.remove(&request_id) {
        Some(request) => {
            end(request);
            true
        }
        None => false,
    }
}
