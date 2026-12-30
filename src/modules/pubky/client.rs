use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use once_cell::sync::Lazy;
use pubky::{Pubky, PubkyHttpClient, PubkySession};
use tokio::sync::Mutex as TokioMutex;
use url::Url;

use super::errors::{describe, PubkyError};
use super::new_accounts::NewAccounts;
use super::prepared_sign_up::PreparedSignUp;

/// Request timeout used until [`pubky_configure_client`] sets another one.
pub const DEFAULT_PUBKY_REQUEST_TIMEOUT_SECS: u64 = 30;

/// Pubky client settings.
///
/// Identity records go through HTTP PKARR relays, never the DHT directly, so
/// mobile networks that block UDP still work.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct PubkyClientConfig {
    /// Request timeout for Pubky HTTP operations in seconds. Must be above zero.
    pub request_timeout_secs: u64,
    /// Host running local Pubky testnet services, or `None` for the public network.
    ///
    /// Unless `auth_relay_url` overrides it, grant auth then uses the local
    /// testnet relay at `http://<host>:15412/inbox/`.
    pub local_testnet_host: Option<String>,
    /// Grant-auth relay inbox URL, or `None` for Pubky's default relay.
    pub auth_relay_url: Option<String>,
}

impl Default for PubkyClientConfig {
    fn default() -> Self {
        Self {
            request_timeout_secs: DEFAULT_PUBKY_REQUEST_TIMEOUT_SECS,
            local_testnet_host: None,
            auth_relay_url: None,
        }
    }
}

struct ClientState {
    pubky: Pubky,
    auth_relay_url: Option<Url>,
    request_timeout: Duration,
    new_accounts: Arc<NewAccounts>,
    prepared_sign_up: Arc<PreparedSignUp>,
}

static CLIENT: Lazy<RwLock<Option<Arc<ClientState>>>> = Lazy::new(|| RwLock::new(None));

/// One secret's live session, restored on first use.
type SessionSlot = Arc<TokioMutex<Option<Arc<PubkySession>>>>;

/// Live sessions restored from exported secrets, keyed by a hash of the secret.
///
/// Restoring a grant mints a fresh bearer and replaces the previous one, so
/// every call that uses the same secret shares one live session. Each secret
/// has its own slot: a slow restore or check for one secret never holds up
/// calls for another, and the map itself is locked only to find the slot.
static SESSIONS: Lazy<Mutex<HashMap<[u8; 32], SessionSlot>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn sessions() -> std::sync::MutexGuard<'static, HashMap<[u8; 32], SessionSlot>> {
    SESSIONS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The slot for `session_secret`, created when missing.
pub(super) fn session_slot(session_secret: &str) -> SessionSlot {
    sessions()
        .entry(secret_key(session_secret))
        .or_default()
        .clone()
}

/// Return the default Pubky client settings.
pub fn default_pubky_client_config() -> PubkyClientConfig {
    PubkyClientConfig::default()
}

/// Replace the shared Pubky client used by every Pubky call.
///
/// Call it once at startup, before other Pubky calls; it also forgets the
/// sessions restored with the previous client.
pub async fn pubky_configure_client(config: PubkyClientConfig) -> Result<(), PubkyError> {
    let state = Arc::new(build_client(&config)?);
    *CLIENT.write().map_err(|_| poisoned())? = Some(state);
    sessions().clear();
    Ok(())
}

/// Use `pubky` as the shared client until the next configure call.
#[cfg(test)]
pub(super) fn use_test_client(pubky: Pubky) {
    use_test_client_with_auth_relay(pubky, None);
}

/// [`use_test_client`] with grant auth going through `auth_relay_url`.
#[cfg(test)]
pub(super) fn use_test_client_with_auth_relay(pubky: Pubky, auth_relay_url: Option<Url>) {
    let state = ClientState {
        pubky,
        auth_relay_url,
        request_timeout: Duration::from_secs(DEFAULT_PUBKY_REQUEST_TIMEOUT_SECS),
        new_accounts: Arc::default(),
        prepared_sign_up: Arc::default(),
    };
    *CLIENT.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(state));
    sessions().clear();
}

fn build_client(config: &PubkyClientConfig) -> Result<ClientState, PubkyError> {
    if config.request_timeout_secs == 0 {
        return Err(PubkyError::invalid(
            "Pubky request timeout must be greater than zero",
        ));
    }
    let mut builder = PubkyHttpClient::builder();
    if let Some(host) = config.local_testnet_host.as_deref() {
        let supported = matches!(
            url::Host::parse(host),
            Ok(url::Host::Domain(_) | url::Host::Ipv4(_))
        );
        if host.is_empty() || host.trim() != host || !supported {
            return Err(PubkyError::invalid("Pubky local testnet host is invalid"));
        }
        builder.testnet_with_host(host);
    }
    // Relays do the DHT work; waiting for a direct DHT operation as well would
    // delay signup on networks that block UDP.
    builder.pkarr(|pkarr| pkarr.no_dht());
    builder.request_timeout(Duration::from_secs(config.request_timeout_secs));
    let client = builder.build().map_err(|e| PubkyError::ResolutionFailed {
        reason: format!("create Pubky client failed: {e}"),
    })?;

    let relay = config.auth_relay_url.clone().or_else(|| {
        config
            .local_testnet_host
            .as_ref()
            .map(|host| format!("http://{host}:15412/inbox/"))
    });
    let auth_relay_url = relay
        .map(|relay| {
            let url = Url::parse(&relay)
                .map_err(|e| PubkyError::invalid(format!("invalid Pubky auth relay URL: {e}")))?;
            if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                return Err(PubkyError::invalid(
                    "Pubky auth relay must be an absolute HTTP(S) URL",
                ));
            }
            Ok(url)
        })
        .transpose()?;

    Ok(ClientState {
        pubky: Pubky::with_client(client),
        auth_relay_url,
        request_timeout: Duration::from_secs(config.request_timeout_secs),
        new_accounts: Arc::default(),
        prepared_sign_up: Arc::default(),
    })
}

fn state() -> Result<Arc<ClientState>, PubkyError> {
    if let Some(state) = CLIENT.read().map_err(|_| poisoned())?.as_ref() {
        return Ok(state.clone());
    }
    let mut guard = CLIENT.write().map_err(|_| poisoned())?;
    if let Some(state) = guard.as_ref() {
        return Ok(state.clone());
    }
    let state = Arc::new(build_client(&PubkyClientConfig::default())?);
    *guard = Some(state.clone());
    Ok(state)
}

fn poisoned() -> PubkyError {
    PubkyError::ResolutionFailed {
        reason: "Pubky client state unavailable".into(),
    }
}

/// The shared Pubky client.
pub(crate) fn get_pubky() -> Result<Pubky, PubkyError> {
    Ok(state()?.pubky.clone())
}

/// The grant-auth relay set by the client config, or `None` for Pubky's default.
pub(crate) fn auth_relay_url() -> Result<Option<Url>, PubkyError> {
    Ok(state()?.auth_relay_url.clone())
}

/// The accounts that sign-ups through the shared client created.
pub(super) fn new_accounts() -> Result<Arc<NewAccounts>, PubkyError> {
    Ok(state()?.new_accounts.clone())
}

/// What a sign-up, or the look ahead of it, uses of the shared client. Taken
/// together, so that what a look found serves the client it ran on.
pub(super) struct SignUpClient {
    pub(super) pubky: Pubky,
    pub(super) new_accounts: Arc<NewAccounts>,
    pub(super) prepared_sign_up: Arc<PreparedSignUp>,
}

pub(super) fn sign_up_client() -> Result<SignUpClient, PubkyError> {
    let state = state()?;
    Ok(SignUpClient {
        pubky: state.pubky.clone(),
        new_accounts: state.new_accounts.clone(),
        prepared_sign_up: state.prepared_sign_up.clone(),
    })
}

/// Drop what a look ahead of a sign-up found, as a sign-out or wipe does.
/// Sets up no client.
pub(crate) fn drop_prepared_sign_up() {
    if let Ok(guard) = CLIENT.read() {
        if let Some(state) = guard.as_ref() {
            state.prepared_sign_up.discard();
        }
    }
}

/// The request timeout of the shared client.
pub(crate) fn request_timeout() -> Result<Duration, PubkyError> {
    Ok(state()?.request_timeout)
}

fn secret_key(secret: &str) -> [u8; 32] {
    *blake3::hash(secret.as_bytes()).as_bytes()
}

/// The live session for `session_secret`, restored on first use.
///
/// Accepts grant secrets and legacy cookie secrets.
async fn cached_session(session_secret: &str) -> Result<Arc<PubkySession>, PubkyError> {
    in_slot(session_secret, |slot| async move {
        let mut cached = slot.lock().await;
        if let Some(session) = cached.as_ref() {
            return Ok(session.clone());
        }
        let session = Arc::new(restore(session_secret).await?);
        *cached = Some(session.clone());
        Ok(session)
    })
    .await
}

/// Run `op` on the slot for `session_secret`; when it fails or its caller
/// drops it (a cancelled read), drop the slot unless it holds a session or
/// another call holds it.
pub(super) async fn in_slot<T, F, Fut>(session_secret: &str, op: F) -> Result<T, PubkyError>
where
    F: FnOnce(SessionSlot) -> Fut,
    Fut: Future<Output = Result<T, PubkyError>>,
{
    struct PruneUnlessDone<'a> {
        session_secret: &'a str,
        done: bool,
    }
    impl Drop for PruneUnlessDone<'_> {
        fn drop(&mut self) {
            if !self.done {
                prune_slot(self.session_secret);
            }
        }
    }
    let mut guard = PruneUnlessDone {
        session_secret,
        done: false,
    };
    // The slot's handle is gone before the guard prunes, so it can count.
    let result = op(session_slot(session_secret)).await;
    guard.done = result.is_ok();
    result
}

#[cfg(test)]
pub(super) fn has_session_slot(session_secret: &str) -> bool {
    sessions().contains_key(&secret_key(session_secret))
}

/// Drop the slot for `session_secret` when it is empty and only the map holds
/// it. Nobody can take it meanwhile, since that needs the map's lock.
fn prune_slot(session_secret: &str) {
    let key = secret_key(session_secret);
    let mut sessions = sessions();
    let unused = sessions.get(&key).is_some_and(|slot| {
        Arc::strong_count(slot) == 1 && slot.try_lock().is_ok_and(|cached| cached.is_none())
    });
    if unused {
        sessions.remove(&key);
    }
}

async fn restore(session_secret: &str) -> Result<PubkySession, PubkyError> {
    get_pubky()?
        .restore_session(session_secret)
        .await
        .map_err(|e| {
            if super::errors::is_retryable(&e) {
                PubkyError::transport(describe("restore Pubky session", &e))
            } else {
                PubkyError::AuthFailed {
                    reason: describe("restore Pubky session", &e),
                }
            }
        })
}

/// Run `op` with the live session for `session_secret`.
///
/// The homeserver keeps one bearer per grant, so a restore of the same secret
/// elsewhere (another process, or an import here) leaves the cached session
/// dead. When the homeserver rejects `op`'s session and no longer knows it,
/// the session is restored once and `op` runs again; its second result is
/// final.
pub(crate) async fn with_session<T, F, Fut>(session_secret: &str, op: F) -> Result<T, PubkyError>
where
    F: Fn(PubkySession) -> Fut,
    Fut: Future<Output = Result<T, PubkyError>>,
{
    let session = cached_session(session_secret).await?;
    let err = match op((*session).clone()).await {
        Ok(value) => return Ok(value),
        Err(err) => err,
    };
    if !may_be_dead_session(&err) {
        return Err(err);
    }
    match session.revalidate().await {
        Ok(None) => {}
        // Whether the session is dead is still unknown: worth a retry.
        Err(e) if super::errors::is_retryable(&e) => {
            return Err(PubkyError::transport(super::errors::describe(
                "check Pubky session",
                &e,
            )))
        }
        _ => return Err(err),
    }
    let fresh = replace_dead_session(session_secret, &session).await?;
    op((*fresh).clone()).await
}

/// The error a homeserver's 401 or 403 for a replaced bearer is reported as.
///
/// Other failures never repeat the call: a lost response may come after the
/// homeserver applied a write.
pub(super) fn may_be_dead_session(err: &PubkyError) -> bool {
    matches!(err, PubkyError::Identity { .. })
}

/// The live session for `session_secret` once `dead` is known to be dead:
/// the session another call restored meanwhile, or a fresh restore.
async fn replace_dead_session(
    session_secret: &str,
    dead: &Arc<PubkySession>,
) -> Result<Arc<PubkySession>, PubkyError> {
    in_slot(session_secret, |slot| async move {
        let mut cached = slot.lock().await;
        if let Some(session) = cached.as_ref() {
            if !Arc::ptr_eq(session, dead) {
                return Ok(session.clone());
            }
        }
        *cached = None;
        let session = Arc::new(restore(session_secret).await?);
        *cached = Some(session.clone());
        Ok(session)
    })
    .await
}

/// The live session for `session_secret`, restored when none is cached or the
/// homeserver no longer knows the cached one.
///
/// Every restore replaces the grant's bearer, so a live cached session is kept:
/// calls already holding it keep working.
pub(crate) async fn live_session_for_import(
    session_secret: &str,
    map_err: impl FnOnce(pubky::Error) -> PubkyError,
) -> Result<PubkySession, PubkyError> {
    in_slot(session_secret, |slot| async move {
        let mut cached = slot.lock().await;
        if let Some(session) = cached.clone() {
            match session.revalidate().await {
                Ok(Some(_)) => return Ok((*session).clone()),
                Ok(None) => {}
                Err(e) if super::errors::is_retryable(&e) => {
                    return Err(PubkyError::transport(describe(
                        "check the cached Pubky session",
                        &e,
                    )))
                }
                Err(_) => {}
            }
        }
        // Even a failed restore may have replaced the bearer, so the cached session
        // is dead either way; the next call restores again.
        *cached = None;
        let session = get_pubky()?
            .restore_session(session_secret)
            .await
            .map_err(map_err)?;
        *cached = Some(Arc::new(session.clone()));
        Ok(session)
    })
    .await
}

/// Keep `session` as the live session for `session_secret`.
pub(crate) async fn remember_session(session_secret: &str, session: PubkySession) {
    *session_slot(session_secret).lock().await = Some(Arc::new(session));
}

/// Forget the live session for `session_secret` unless a call is using it.
///
/// A call holds its session's `Arc` until it ends, so a cached session held
/// only by the cache is idle. A session in use stays: dropping it would make
/// the next call mint a new bearer under the running one.
pub(crate) async fn forget_idle_session(session_secret: &str) {
    let slot = sessions().get(&secret_key(session_secret)).cloned();
    if let Some(slot) = slot {
        let mut cached = slot.lock().await;
        if cached
            .as_ref()
            .is_some_and(|session| Arc::strong_count(session) == 1)
        {
            *cached = None;
        }
    }
    prune_slot(session_secret);
}

/// Forget the live session for `session_secret`.
pub(crate) async fn forget_session(session_secret: &str) {
    let slot = sessions().get(&secret_key(session_secret)).cloned();
    if let Some(slot) = slot {
        *slot.lock().await = None;
    }
    prune_slot(session_secret);
}
