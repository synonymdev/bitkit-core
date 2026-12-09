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
use tokio::sync::{watch, Mutex as TokioMutex};
use zeroize::Zeroizing;

use super::client::{
    auth_relay_url, forget_idle_session, forget_session, get_pubky, request_timeout,
};
use super::errors::{describe, retryable_or_identity, PubkyError};
use super::grant::{
    grant_result, parse_client_id, parse_grant_capabilities, same_permissions,
    session_capabilities, validate_grant_client, PubkyGrantSession,
};
use super::keys::keypair_from_hex;

const MAX_AWAIT_SECS: u64 = 600;
/// How long a request waits in the background for the relay to deliver its
/// approval. pubky 0.16 polls the relay without end, so an abandoned request
/// would poll forever. An approval delivered in time is always completed.
const MAX_REQUEST_LIFETIME: Duration = Duration::from_secs(3600);
/// How often the background wait checks whether the relay delivered.
const DELIVERY_CHECK_INTERVAL: Duration = Duration::from_millis(250);
/// How long a finished request keeps its result for later awaits before it
/// ends and drops its secrets.
const RESULT_KEPT_FOR: Duration = Duration::from_secs(MAX_AWAIT_SECS);

static REQUESTS: Lazy<TokioMutex<HashMap<String, Request>>> =
    Lazy::new(|| TokioMutex::new(HashMap::new()));

type Outcome = Result<PubkyGrantSession, PubkyError>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Waiting,
    /// `outcome` holds the result.
    Done,
    Cancelled,
}

/// A started request. A task waits for its approval from the start, whether
/// or not anyone awaits it, so no approval is lost to an await's timeout or a
/// dropped caller. Awaits read the result without taking it, so an await whose
/// caller is gone takes nothing from the next one. The task, awaits and cancel
/// settle a request only while holding [`REQUESTS`], and only while it is
/// still the entry under its id.
struct Request {
    /// What the caller got back, returned again when the same request starts again.
    info: PubkyGrantAuthRequest,
    capabilities: pubky::Capabilities,
    state: Arc<watch::Sender<State>>,
    outcome: Arc<std::sync::Mutex<Option<Outcome>>>,
    /// Turns true once the request stopped reading its relay inbox.
    listening_done: watch::Receiver<bool>,
}

fn is_entry(
    requests: &HashMap<String, Request>,
    id: &str,
    outcome: &Arc<std::sync::Mutex<Option<Outcome>>>,
) -> bool {
    requests
        .get(id)
        .is_some_and(|r| Arc::ptr_eq(&r.outcome, outcome))
}

fn lock(outcome: &std::sync::Mutex<Option<Outcome>>) -> std::sync::MutexGuard<'_, Option<Outcome>> {
    outcome.lock().unwrap_or_else(|e| e.into_inner())
}

/// A started grant auth request.
///
/// Store `client_secret_key` and `auth_secret` (both secret) to start the same
/// request again after a restart, so an approval the signer sends later still
/// arrives. The relay hands an approval out once: a process that started the
/// request receives it as soon as the signer sends it, awaited or not, and a
/// restarted request then waits in vain. So bound how often the app starts the
/// same request again before it starts a new one.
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
/// The request waits for the signer's approval from here on, in the
/// background for an hour, plus three request timeouts (an hour at most) so that an approval
/// the relay was handing out at the hour completes (an approval first sent in
/// that time also counts), then keeps its result for ten minutes, for
/// every [`pubky_await_grant_auth`] in that time, unless
/// [`pubky_cancel_grant_auth`] ends it. Pass the `client_secret_key` and
/// `auth_secret` of an earlier request to start that same request again, for
/// example after the app restarted while the signer was open; leave both
/// `None` for a new one. While that request is still known in this process, it
/// is returned as is, with its `request_id`, unless its relay failed
/// ([`PubkyError::Transport`]): then it starts over.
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
        // Only a request whose relay failed starts over below; any other
        // result stays for the next await, an AuthFailed included.
        let relay_failed = matches!(
            *lock(&open.outcome),
            Some(Err(PubkyError::Transport { .. }))
        );
        if !relay_failed {
            return Ok(open.info.clone());
        }
        let id = open.info.request_id.clone();
        requests.remove(&id);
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
    let state = Arc::new(watch::channel(State::Waiting).0);
    let outcome = Arc::new(std::sync::Mutex::new(None));
    let (task_state, slot, id, requested) = (
        state.clone(),
        outcome.clone(),
        request_id.clone(),
        caps.clone(),
    );
    let ack_grace = request_timeout()?
        .saturating_mul(3)
        .min(MAX_REQUEST_LIFETIME);
    let (listening, listening_done) = watch::channel(false);
    tokio::spawn(async move {
        let result = complete(
            flow,
            &cid,
            &requested,
            relay.as_ref(),
            &task_state,
            ack_grace,
        )
        .await;
        // `complete` took the flow, whose drop stopped its relay listener.
        listening.send_replace(true);
        let unclaimed = {
            let requests = REQUESTS.lock().await;
            if is_entry(&requests, &id, &slot) {
                *lock(&slot) = Some(result);
                task_state.send_replace(State::Done);
                None
            } else {
                Some(result)
            }
        };
        // Cancelled: an approval nobody collects leaves no live session behind.
        if let Some(result) = unclaimed {
            if let Ok(session) = result {
                forget_session(&session.session_secret).await;
            }
            return;
        }
        // The result stays for later awaits, then the request ends and keeps
        // no secrets. Its session leaves the cache unless a call is using it,
        // as an await's caller may be gone; an app that holds it restores it on
        // its next call.
        tokio::time::sleep(RESULT_KEPT_FOR).await;
        let ended = {
            let mut requests = REQUESTS.lock().await;
            if !is_entry(&requests, &id, &slot) {
                return;
            }
            let Some(request) = requests.remove(&id) else {
                return;
            };
            let taken = lock(&request.outcome).take();
            taken
        };
        if let Some(Ok(session)) = ended {
            forget_idle_session(&session.session_secret).await;
        }
    });
    requests.insert(
        request_id,
        Request {
            info: request.clone(),
            capabilities: caps,
            state,
            outcome,
            listening_done,
        },
    );
    Ok(request)
}

/// Wait for the approval of `flow` and turn it into a grant session holding
/// exactly `capabilities`.
async fn complete(
    flow: PubkyGrantAuthFlow,
    client_id: &pubky::ClientId,
    capabilities: &pubky::Capabilities,
    relay: Option<&url::Url>,
    state: &watch::Sender<State>,
    ack_grace: Duration,
) -> Outcome {
    // An approval the relay hands out within the hour reaches this wait within
    // two request timeouts (reading the poll's answer, then acknowledging it,
    // after which the relay no longer holds it), so the wait runs `ack_grace`,
    // three request timeouts (an hour at most), past the hour.
    let deadline = tokio::time::Instant::now() + MAX_REQUEST_LIFETIME + ack_grace;
    // Subscribed before the first check, so no cancel slips between the check
    // and the wait.
    let mut changes = state.subscribe();
    // `try_poll_once` completes a delivered approval without a deadline, so
    // the lifetime only ends a request the relay never delivered to.
    let session = loop {
        match flow.try_poll_once().await {
            Ok(Some(session)) => break session,
            Ok(None) if tokio::time::Instant::now() >= deadline => {
                return Err(PubkyError::transport(
                    "Pubky auth request was not approved within an hour",
                ))
            }
            // A cancel stops the wait only before delivery, so a received
            // approval is always completed and then forgotten.
            Ok(None) if *changes.borrow_and_update() == State::Cancelled => {
                return Err(PubkyError::refused("Pubky auth request was cancelled"))
            }
            // A cancel wakes the wait at once, so the relay poll stops soon.
            Ok(None) => {
                tokio::select! {
                    () = tokio::time::sleep(DELIVERY_CHECK_INTERVAL) => {}
                    _ = changes.changed() => {}
                }
            }
            Err(e) if is_relay_failure(&e, relay) => {
                let expired = matches!(
                    e,
                    pubky::Error::Authentication(pubky::errors::AuthError::RequestExpired)
                );
                return Err(match super::errors::server_status(&e) {
                    Some(_) => PubkyError::transport(describe(
                        "poll the Pubky auth relay or complete the approval",
                        &e,
                    )),
                    None if expired => {
                        PubkyError::transport(describe("poll the Pubky auth relay", &e))
                    }
                    None => retryable_or_identity("poll the Pubky auth relay", e),
                });
            }
            Err(e) => {
                return Err(PubkyError::AuthFailed {
                    reason: describe(
                        "complete the received Pubky approval; start a new request",
                        &e,
                    ),
                })
            }
        }
    };
    // SECURITY: the signer chose what to grant; take only exactly what was asked.
    let held = session_capabilities(&session);
    // The relay no longer holds the approval, so the app starts a new request.
    if !same_permissions(&held, capabilities) {
        return Err(PubkyError::AuthFailed {
            reason: format!(
                "Pubky session capabilities `{held}` did not match requested \
                 `{capabilities}`; start a new request"
            ),
        });
    }
    validate_grant_client(&session, client_id).await?;
    grant_result(session, client_id, held).await
}

/// Wait up to `timeout_secs` (1 to 600) for the signer's approval of a started
/// request, and return its grant session, which later calls use by its secret.
///
/// The request keeps waiting in the background between awaits, so an await
/// that timed out or was dropped loses nothing, and its result stays for ten
/// minutes: every await in that time returns it. On [`PubkyError::Transport`]
/// (the wait timed out, or the relay or the homeserver failed), start the
/// request again with the same `client_secret_key` and `auth_secret` and await
/// the `request_id` that returns: the open request while it still waits or
/// holds another result, or the request started over once its relay failed.
/// Any HTTP error answer is [`PubkyError::Transport`], since a relay's and a
/// homeserver's look alike, so it can come after the approval was received,
/// which the relay then no longer holds: bound those restarts (see
/// [`PubkyGrantAuthRequest`]). [`PubkyError::AuthFailed`] means a received
/// approval could not be completed: start a new request, which the signer
/// approves again. After [`pubky_cancel_grant_auth`] no await returns the
/// request's result.
pub async fn pubky_await_grant_auth(
    request_id: String,
    timeout_secs: u64,
) -> Result<PubkyGrantSession, PubkyError> {
    if timeout_secs == 0 || timeout_secs > MAX_AWAIT_SECS {
        return Err(PubkyError::invalid(format!(
            "timeout_secs must be 1 to {MAX_AWAIT_SECS}"
        )));
    }
    let (mut state, outcome) = {
        let requests = REQUESTS.lock().await;
        let request = requests
            .get(&request_id)
            .ok_or_else(|| PubkyError::invalid("no started Pubky auth request with this id"))?;
        (request.state.subscribe(), request.outcome.clone())
    };
    let settled = tokio::time::timeout(
        Duration::from_secs(timeout_secs),
        state.wait_for(|state| *state != State::Waiting),
    )
    .await
    .map(|state| state.map(|state| *state));
    match settled {
        Err(_) => {
            return Err(PubkyError::transport(
                "Pubky auth request was not approved in time; await it again",
            ))
        }
        Ok(Ok(State::Done)) => {}
        Ok(_) => return Err(PubkyError::refused("Pubky auth request was cancelled")),
    }
    // Under the requests lock, so a cancel cannot slip between the check and
    // the read.
    let _requests = REQUESTS.lock().await;
    if *state.borrow() == State::Cancelled {
        return Err(PubkyError::refused("Pubky auth request was cancelled"));
    }
    let result = lock(&outcome).clone().unwrap_or_else(|| {
        Err(PubkyError::refused(
            "Pubky auth request was cancelled or ended",
        ))
    });
    result
}

/// Whether `err` may have come from polling the relay, so the approval may
/// still be unread.
///
/// pubky 0.16.2 acknowledges (deletes) the relay message as soon as it polls
/// it, before the exchange with the homeserver; only a failure of the relay
/// itself, or the relay channel expiring, leaves the approval unread. An HTTP
/// error answer carries no URL, so a relay's and a homeserver's look alike;
/// every one counts here, since reading a relay error as a received approval
/// would make the user approve twice. So does a transport error without a URL,
/// such as a connection cut while reading the relay's answer.
pub(super) fn is_relay_failure(err: &pubky::Error, relay: Option<&url::Url>) -> bool {
    use pubky::errors::RequestError;
    match err {
        pubky::Error::Request(RequestError::Transport(e)) => match (e.url(), relay) {
            (Some(url), Some(relay)) => is_under_relay(url, relay),
            (Some(_), None) => false,
            (None, _) => true,
        },
        pubky::Error::Request(RequestError::Server { .. }) => true,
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
/// returns [`PubkyError::Refused`]) and one keeping its result for later
/// awaits, whose session then leaves the cache unless a call is using it.
/// Returns once the request stopped reading its relay inbox, with whether the
/// request was still known.
pub async fn pubky_cancel_grant_auth(request_id: String) -> bool {
    let (taken, mut listening_done) = {
        let mut requests = REQUESTS.lock().await;
        let Some(request) = requests.remove(&request_id) else {
            return false;
        };
        request.state.send_replace(State::Cancelled);
        let taken = lock(&request.outcome).take();
        (taken, request.listening_done)
    };
    // The relay listener stops before cancel returns, so a request started
    // again with the same secrets is the only one reading the inbox. A
    // delivery already under way finishes first, within three request
    // timeouts.
    let limit = request_timeout()
        .map(|timeout| timeout.saturating_mul(3))
        .unwrap_or(Duration::from_secs(90));
    let _ = tokio::time::timeout(limit, listening_done.wait_for(|done| *done)).await;
    // The session leaves the cache, even after an await returned it, unless a
    // call is using it: that await's caller may be gone, and an app that holds
    // the session restores it on its next call. One still completing is
    // forgotten by its task.
    if let Some(Ok(session)) = taken {
        forget_idle_session(&session.session_secret).await;
    }
    true
}
