//! Pubky grant sessions: sign-up, sign-in, import, revocation and checked auth
//! approval, ported from Paykit v0.1 (`paykit-sdk/src/pubky_session.rs`) so
//! existing grants and their client IDs keep working.

use std::fmt;
use std::future::Future;
use std::str::FromStr;

use pubky::deep_links::{DeepLink, GrantApprovalFormat, SignupGrantDeepLink};
use pubky::pkarr::{errors::ResolveError, ResolvePolicy};
use pubky::{
    AuthFlowKind, Capabilities, Capability, ClientId, Pubky, PubkyGrantAuthFlow, PubkySession,
    PubkySigner, PublicKey,
};
use zeroize::Zeroizing;

use super::client::{
    auth_relay_url, drop_prepared_sign_up, forget_session, get_pubky, live_session_for_import,
    remember_session, sign_up_client, SignUpClient,
};
use super::errors::{describe, retryable_or_identity, server_status, PubkyError};
use super::keys::{keypair_from_hex, parse_public_key};

const GRANT_REVOCATION_MAX_ATTEMPTS: usize = 4;
/// How long a self-approved sign-in waits for its approval on the relay.
/// pubky 0.16 polls the relay without end, so a stalled relay would hang.
const SELF_APPROVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// A Pubky grant session created or restored by bitkit-core.
#[derive(uniffi::Record, Clone)]
pub struct PubkyGrantSession {
    /// Secret that restores this grant session. Keep it in secure storage.
    pub session_secret: String,
    /// Identity public key, raw z32.
    pub public_key: String,
    /// Application identifier recorded in the grant.
    pub client_id: String,
    /// Capabilities the session holds, as canonical Pubky capability text.
    pub capabilities: String,
}

impl fmt::Debug for PubkyGrantSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PubkyGrantSession")
            .field("session_secret", &"<redacted>")
            .field("public_key", &self.public_key)
            .field("client_id", &self.client_id)
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

/// Sign up on a homeserver and return a grant session with exactly `capabilities`.
///
/// Signing up never moves an identity to another homeserver: when the
/// identity's homeserver record names a different one, this fails with
/// [`PubkyError::Refused`] before anything reaches the homeserver, so no signup
/// code is spent; sign in instead. When the homeserver already has the
/// account, its homeserver record is published again, so retrying after any
/// failure with the same inputs is safe. A refused code is
/// [`PubkyError::SignupCodeRejected`]; [`PubkyError::Transport`] means retry later.
///
/// When this call created the account, the first [`publish_pubky_profile`] of
/// the identity in this process checks less before it writes.
///
/// After [`pubky_prepare_grant_sign_up`] answered `true`, the record check
/// before the signup looks into the PKARR caches only, when they have no record
/// of the identity either.
///
/// What was looked up ahead is taken at the call of this function and not at
/// the returned future's first poll, which may come after the next look ahead.
/// The exported function calls this one at its own first poll, before it hands
/// the future to the runtime, so there that first poll is what counts.
///
/// [`publish_pubky_profile`]: super::publish_pubky_profile
pub fn pubky_grant_sign_up(
    secret_key_hex: String,
    homeserver_public_key: String,
    signup_code: Option<String>,
    client_id: String,
    capabilities: String,
) -> impl Future<Output = Result<PubkyGrantSession, PubkyError>> {
    let prepared = sign_up_inputs(
        &secret_key_hex,
        &homeserver_public_key,
        &client_id,
        &capabilities,
    )
    // A look ahead serves one sign-up, also one that fails here.
    .inspect_err(|_| drop_prepared_sign_up())
    .and_then(|inputs| {
        let client = sign_up_client()?;
        let looked_ahead = client.prepared_sign_up.take(&inputs.0.public_key());
        Ok((inputs, client, looked_ahead))
    });
    async move {
        let (inputs, client, looked_ahead) = prepared?;
        sign_up(inputs, client, looked_ahead, signup_code, capabilities).await
    }
}

async fn sign_up(
    (keypair, homeserver, client_id): (pubky::Keypair, PublicKey, ClientId),
    client: SignUpClient,
    looked_ahead: impl Future<Output = bool>,
    signup_code: Option<String>,
    capabilities: String,
) -> Result<PubkyGrantSession, PubkyError> {
    // What an earlier sign-up created says nothing about the account now.
    client.new_accounts.take(&keypair.public_key());
    let looked_ahead = looked_ahead.await;
    let signer = client.pubky.signer(keypair.clone());
    if !(looked_ahead && caches_hold_no_record(&client.pubky, &keypair.public_key()).await?) {
        ensure_sign_up_keeps_homeserver(&client.pubky, &signer, &homeserver).await?;
    }
    let created = ensure_pubky_account(&signer, &homeserver, signup_code.as_deref()).await?;
    let session = sign_in(&signer, &client_id, &capabilities).await?;
    if created {
        client.new_accounts.mark(&keypair.public_key());
    }
    Ok(session)
}

fn sign_up_inputs(
    secret_key_hex: &str,
    homeserver_public_key: &str,
    client_id: &str,
    capabilities: &str,
) -> Result<(pubky::Keypair, PublicKey, ClientId), PubkyError> {
    let keypair = keypair_from_hex(secret_key_hex)?;
    let homeserver = parse_public_key(homeserver_public_key)?;
    let client_id = parse_client_id(client_id)?;
    // Before the signup, which may spend a single-use code.
    let _ = parse_grant_capabilities(capabilities)?;
    Ok((keypair, homeserver, client_id))
}

/// Look up the homeserver record of an identity before the user confirms its
/// [`pubky_grant_sign_up`], so that the sign-up has less to wait for.
///
/// Returns `true` when the identity names no homeserver, so it has no files to
/// read either: neither the network nor the PKARR caches have a record, or the
/// newest one names none. `false` means that it names one. An error means the
/// look can't tell, never that there is none. Nothing is published.
///
/// After `true`, the next sign-up of this identity on the same client, started
/// less than a minute after this answer, looks into the caches only, and waits
/// for this call if it still runs. The minute passes on the monotonic and on
/// the wall clock. A homeserver record published in between that the caches
/// don't hold is then replaced by that sign-up. Any other result leaves the
/// sign-up as it is, and so does a sign-out, a wipe or a call of this or of the
/// sign-up for another identity before it. None of these keeps a sign-up
/// waiting for this call.
///
/// The look belongs to the client. Whether it comes before or after those goes
/// by the call of this function and not by the returned future's first poll: a
/// runtime may get to that only after the user left. The exported function calls
/// this one at its own first poll. A sign-out and a wipe count from their first
/// poll too, a discard from its call.
pub fn pubky_prepare_grant_sign_up(
    public_key: String,
) -> impl Future<Output = Result<bool, PubkyError>> {
    let look = look_ahead(&public_key).inspect_err(|_| drop_prepared_sign_up());
    async move { look?.await }
}

fn look_ahead(
    public_key: &str,
) -> Result<impl Future<Output = Result<bool, PubkyError>>, PubkyError> {
    let identity = parse_public_key(public_key)?;
    let client = sign_up_client()?;
    let (pubky, owner) = (client.pubky, identity.clone());
    let look = async move { names_no_homeserver(&pubky, &owner).await };
    Ok(client.prepared_sign_up.look(&identity, look))
}

/// Forget what [`pubky_prepare_grant_sign_up`] found, when the user leaves
/// without signing up.
pub fn pubky_discard_prepared_grant_sign_up() -> Result<(), PubkyError> {
    drop_prepared_sign_up();
    Ok(())
}

/// Sign in with the identity's secret key and return a grant session with
/// exactly `capabilities`.
///
/// This self-approves a grant auth request, so the auth relay must be
/// reachable. [`PubkyError::Transport`] means retry later. A failure does not
/// show whether the account exists, so never fall back to sign-up on its own.
pub async fn pubky_grant_sign_in(
    secret_key_hex: String,
    client_id: String,
    capabilities: String,
) -> Result<PubkyGrantSession, PubkyError> {
    let keypair = keypair_from_hex(&secret_key_hex)?;
    let client_id = parse_client_id(&client_id)?;
    let signer = get_pubky()?.signer(keypair);
    sign_in(&signer, &client_id, &capabilities).await
}

/// Restore a grant session secret, including one Paykit v0.1 exported.
///
/// The grant must belong to `client_id` and cover every capability in
/// `capabilities`. When `secret_key_hex` is given, it must be the key of the
/// session's identity. A live session bitkit-core already holds for this
/// secret is kept; otherwise the grant is restored, which replaces its previous
/// bearer. Every later bitkit-core call with this secret reuses the session.
pub async fn pubky_import_grant_session(
    session_secret: String,
    client_id: String,
    capabilities: String,
    secret_key_hex: Option<String>,
) -> Result<PubkyGrantSession, PubkyError> {
    let session_secret = Zeroizing::new(session_secret);
    let client_id = parse_client_id(&client_id)?;
    let required = parse_capabilities(&capabilities)?;
    // A restore replaces the grant's bearer, so it updates the cache even when
    // the checks below refuse the import.
    let session = live_session_for_import(&session_secret, |e| {
        retryable_or_identity("restore Pubky grant session", e)
    })
    .await?;
    validate_grant_client(&session, &client_id).await?;
    let held = session_capabilities(&session);
    if !covers(&held, &required) {
        return Err(PubkyError::identity(format!(
            "Pubky session capabilities `{held}` do not cover `{required}`"
        )));
    }
    if let Some(secret_key_hex) = secret_key_hex {
        validate_local_key(&session, &secret_key_hex)?;
    }
    Ok(PubkyGrantSession {
        session_secret: session_secret.to_string(),
        public_key: session.info().public_key().z32(),
        client_id: client_id.to_string(),
        capabilities: held.to_string(),
    })
}

/// Revoke the grant behind `session_secret` on its homeserver, as sign-out.
///
/// Succeeds once the homeserver accepted the sign-out or reports the grant
/// already revoked or expired. A grant this device's clock says has expired is
/// signed out with a proof of the grant, so only on a homeserver that offers
/// that; elsewhere it fails ([`PubkyError::Identity`]), naming the device
/// clock. Fails closed when revocation cannot be confirmed.
///
/// What was looked up ahead of a sign-up is forgotten at the call of this
/// function and not at the returned future's first poll, which may come after
/// the next sign-up or look ahead.
pub fn pubky_revoke_grant_session(
    session_secret: String,
    client_id: String,
) -> impl Future<Output = Result<(), PubkyError>> {
    drop_prepared_sign_up();
    revoke_grant_session(Zeroizing::new(session_secret), client_id)
}

async fn revoke_grant_session(
    session_secret: Zeroizing<String>,
    client_id: String,
) -> Result<(), PubkyError> {
    let client_id = parse_client_id(&client_id)?;
    let pubky = get_pubky()?;
    forget_session(&session_secret).await;
    let mut session = match pubky.restore_session(&session_secret).await {
        Ok(session) => session,
        // pubky refuses to restore a grant past its expiry on this device's
        // clock, which may run fast: let the homeserver end it.
        Err(e) if is_locally_expired_grant(&e) => {
            return revoke_expired_grant(&session_secret, &client_id).await
        }
        Err(e) if is_inactive_grant(&e) => return Ok(()),
        Err(e) => {
            return Err(retryable_or_identity(
                "restore Pubky grant before revocation",
                e,
            ))
        }
    };
    let public_key = session.info().public_key().clone();
    for _ in 0..GRANT_REVOCATION_MAX_ATTEMPTS {
        validate_grant_client(&session, &client_id).await?;
        if session.info().public_key() != &public_key {
            return Err(PubkyError::identity(
                "Pubky grant identity changed during revocation",
            ));
        }
        session
            .signout()
            .await
            .map_err(|(e, _)| retryable_or_identity("revoke Pubky grant", e))?;
        match pubky.restore_session(&session_secret).await {
            // The homeserver accepted the sign-out just above.
            Err(e) if is_inactive_grant(&e) => return Ok(()),
            // The clock passed the grant's expiry meanwhile: sign out again
            // through the path that proves it to the homeserver.
            Err(e) if is_locally_expired_grant(&e) => {
                return revoke_expired_grant(&session_secret, &client_id).await
            }
            Err(e) => return Err(retryable_or_identity("confirm Pubky grant revocation", e)),
            Ok(restored) => session = restored,
        }
    }
    Err(PubkyError::identity(
        "could not confirm Pubky grant revocation because its bearer kept changing",
    ))
}

/// Sign out a grant this device's clock says has expired, with a proof of the
/// grant, since no bearer can be minted for it. A homeserver without proof
/// logout ignores the proof and ends nothing, so this signs out only once the
/// homeserver says it offers proof logout, and otherwise fails, naming the
/// device clock.
async fn revoke_expired_grant(
    session_secret: &str,
    client_id: &ClientId,
) -> Result<(), PubkyError> {
    let credential = pubky::GrantCredential::from_shared_secret(session_secret)
        .map_err(|e| retryable_or_identity("read expired Pubky grant", e))?;
    let homeserver = grant_homeserver(session_secret)?;
    let client = get_pubky()?.client().clone();
    let session = PubkySession::from_grant_credential(client.clone(), credential);
    validate_grant_client(&session, client_id).await?;
    if !offers_proof_logout(&client, &homeserver).await? {
        return Err(PubkyError::identity(
            "this device's clock says the Pubky grant has expired, and its homeserver \
             cannot confirm a sign-out without a live session; check the device clock",
        ));
    }
    // Sent here rather than through pubky's sign-out, which checks proof
    // logout again on its own and, when that check fails, sends an empty
    // bearer that the homeserver answers with 200 without ending anything.
    proof_logout(&client, &homeserver, session_secret).await
}

/// The grant in a session secret and the homeserver it names, the only one its
/// session is for. A cookie session secret names none and is refused with
/// [`PubkyError::Identity`].
pub(super) fn read_grant(
    session_secret: &str,
) -> Result<(pubky::GrantCredential, PublicKey), PubkyError> {
    let grant = pubky::GrantCredential::from_shared_secret(session_secret)
        .map_err(|e| retryable_or_identity("read Pubky grant session", e))?;
    Ok((grant, grant_homeserver(session_secret)?))
}

/// The homeserver that a stored grant names second, after its version.
fn grant_homeserver(session_secret: &str) -> Result<PublicKey, PubkyError> {
    session_secret
        .split(':')
        .nth(1)
        .and_then(|z32| PublicKey::try_from_z32(z32).ok())
        .ok_or_else(|| PubkyError::identity("stored Pubky grant names no homeserver"))
}

/// Sign the grant in `session_secret` out with a proof of it, as pubky 0.16.2
/// does on a homeserver that offers proof logout.
async fn proof_logout(
    client: &pubky::PubkyHttpClient,
    homeserver: &PublicKey,
    session_secret: &str,
) -> Result<(), PubkyError> {
    const CONTEXT: &str = "revoke expired Pubky grant";
    let (owner, body) = proof_logout_body(session_secret, homeserver)?;
    let url = url::Url::parse(&format!("https://{}/auth/grant/session", homeserver.z32()))
        .map_err(|e| PubkyError::identity(format!("{CONTEXT}: {e}")))?;
    let (http, request) = client
        .request_async(pubky::Method::DELETE, url)
        .await
        .map_err(|e| retryable_or_identity(CONTEXT, e))?
        .json(&body)
        .build_split();
    let mut request =
        request.map_err(|e| PubkyError::identity(format!("{CONTEXT}: {}", e.without_url())))?;
    // pubky's ICANN route already names the homeserver here; the grant's
    // owner replaces it, as pubky's own sign-out sends.
    let owner = reqwest13::header::HeaderValue::from_str(&owner.z32())
        .map_err(|e| PubkyError::identity(format!("{CONTEXT}: {e}")))?;
    request.headers_mut().insert("pubky-host", owner);
    let transport =
        |e: reqwest13::Error| PubkyError::transport(format!("{CONTEXT}: {}", e.without_url()));
    let mut response = http.execute(request).await.map_err(transport)?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    // A grant the homeserver already ended counts as signed out. Only these
    // known bodies are matched; the homeserver's text stays out of the error.
    if status.as_u16() == 401 {
        // Matched only when the whole body arrived within the limit.
        let mut body = Vec::new();
        let mut complete = false;
        while body.len() <= 256 {
            match response.chunk().await.map_err(transport)? {
                Some(chunk) => body.extend_from_slice(&chunk),
                None => {
                    complete = true;
                    break;
                }
            }
        }
        if names_an_ended_grant(&body, complete) {
            return Ok(());
        }
    }
    Err(proof_logout_failure(status.as_u16(), CONTEXT))
}

/// Whether a 401 sign-out answer says the grant already ended: its whole body,
/// read to the end within 256 bytes, is one of the homeserver's messages.
pub(super) fn names_an_ended_grant(body: &[u8], complete: bool) -> bool {
    complete
        && body.len() <= 256
        && INACTIVE_GRANT_MESSAGES.contains(&String::from_utf8_lossy(body).trim())
}

/// The error for a proof logout the homeserver refused with `status`: a
/// timeout, rate limit or server failure is retryable.
pub(super) fn proof_logout_failure(status: u16, context: &str) -> PubkyError {
    let error = format!("{context}: HTTP {status}");
    match status {
        408 | 429 | 500..=599 => PubkyError::transport(error),
        _ => PubkyError::identity(error),
    }
}

/// The grant's owner and the proof logout body for the grant in
/// `session_secret`: the grant and a proof of possession of its client key
/// for `homeserver`.
pub(super) fn proof_logout_body(
    session_secret: &str,
    homeserver: &PublicKey,
) -> Result<(PublicKey, serde_json::Value), PubkyError> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    let invalid = || PubkyError::identity("revoke expired Pubky grant: invalid stored grant");
    // `<version>:<homeserver>:<client secret>:<grant>[:<approval>]`
    let mut parts = session_secret.split(':').skip(2);
    let (Some(client_secret), Some(grant_jws)) = (parts.next(), parts.next()) else {
        return Err(invalid());
    };
    let client_secret: [u8; 32] = URL_SAFE_NO_PAD
        .decode(client_secret)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(invalid)?;
    let grant = pubky::GrantClaims::decode(grant_jws).map_err(|_| invalid())?;
    let pop = pubky_common::auth::jws::sign_jws(
        &pubky::Keypair::from_secret(&client_secret),
        pubky::POP_JWS_TYP,
        &pubky::PopProofClaims {
            aud: homeserver.clone(),
            gid: grant.jti,
            nonce: pubky::PopNonce::generate(),
            iat: chrono::Utc::now().timestamp().max(0) as u64,
        },
    );
    Ok((
        grant.iss,
        serde_json::json!({ "grant": grant_jws, "pop": pop }),
    ))
}

/// Whether `homeserver` offers sign-out with a proof of the grant.
async fn offers_proof_logout(
    client: &pubky::PubkyHttpClient,
    homeserver: &PublicKey,
) -> Result<bool, PubkyError> {
    let url = url::Url::parse(&format!("https://{}/info", homeserver.z32()))
        .map_err(|e| PubkyError::identity(format!("homeserver info URL: {e}")))?;
    // pubky's own feature read, which its sign-out uses, keeps to these
    // limits, so this one agrees with it.
    const MAX_INFO_BYTES: usize = 16 * 1024;
    const INFO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
    let context = "read Pubky homeserver info";
    let response = client
        .request_async(pubky::Method::GET, url)
        .await
        .map_err(|e| retryable_or_identity("reach the Pubky homeserver", e))?
        .timeout(INFO_TIMEOUT.min(super::client::request_timeout()?))
        .send()
        .await
        .map_err(|e| PubkyError::transport(format!("{context}: {}", e.without_url())))?;
    // A homeserver without an info page offers no proof logout either.
    let Some(body) = super::resolve::read_response(response, MAX_INFO_BYTES, context).await? else {
        return Ok(false);
    };
    offers_proof_logout_in(&body, context)
}

/// Whether a homeserver's `/info` body lists proof logout.
pub(super) fn offers_proof_logout_in(body: &[u8], context: &str) -> Result<bool, PubkyError> {
    #[derive(serde::Deserialize)]
    struct Info {
        #[serde(default)]
        features: Vec<String>,
    }
    // serde's message quotes the homeserver's text, so it stays out of the error.
    let info: Info = serde_json::from_slice(body)
        .map_err(|_| PubkyError::identity(format!("{context}: invalid response")))?;
    Ok(info
        .features
        .iter()
        .any(|feature| feature == "grant-proof-logout"))
}

/// Approve a Pubky grant auth URL with the identity's secret key.
///
/// The URL's capabilities must exactly match `expected_capabilities` and its
/// client ID must be `client_id` ([`PubkyError::Refused`] otherwise). A signup
/// URL names a homeserver chosen by the requester, so approval never moves an
/// identity away from a homeserver record PKARR still holds: a record naming
/// another homeserver is refused, one naming the requested homeserver is
/// approved without signing up, and only an identity with no record found is
/// signed up there first.
pub async fn pubky_approve_grant_auth(
    auth_url: String,
    expected_capabilities: String,
    client_id: String,
    secret_key_hex: String,
) -> Result<(), PubkyError> {
    let auth_url = Zeroizing::new(auth_url);
    let client_id = parse_client_id(&client_id)?;
    let signer = get_pubky()?.signer(keypair_from_hex(&secret_key_hex)?);
    let signup =
        check_auth_approval(&auth_url, &expected_capabilities, &client_id, &signer).await?;
    approve_checked_auth(&signer, &auth_url, signup).await
}

async fn sign_in(
    signer: &PubkySigner,
    client_id: &ClientId,
    capabilities: &str,
) -> Result<PubkyGrantSession, PubkyError> {
    let caps = parse_grant_capabilities(capabilities)?;
    let mut builder = PubkyGrantAuthFlow::builder(&caps, AuthFlowKind::signin(), client_id.clone())
        .approval_format(GrantApprovalFormat::BareGrant)
        .client(get_pubky()?.client().clone());
    if let Some(relay) = auth_relay_url()? {
        builder = builder.relay(relay);
    }
    let flow = builder
        .start()
        .map_err(|e| PubkyError::identity(describe("start Pubky auth flow", &e)))?;
    let authorization_url = Zeroizing::new(flow.authorization_url().to_string());
    let signup = check_auth_approval(&authorization_url, capabilities, client_id, signer).await?;
    approve_checked_auth(signer, &authorization_url, signup).await?;
    let session = tokio::time::timeout(SELF_APPROVAL_TIMEOUT, flow.await_approval())
        .await
        .map_err(|_| {
            PubkyError::transport("Pubky auth relay did not deliver the approval in time")
        })?
        .map_err(|e| retryable_or_identity("complete Pubky auth flow", e))?;
    let held = session_capabilities(&session);
    if !same_permissions(&held, &caps) {
        return Err(PubkyError::identity(format!(
            "Pubky session capabilities `{held}` did not match requested `{caps}`"
        )));
    }
    validate_grant_client(&session, client_id).await?;
    if session.info().public_key() != &signer.public_key() {
        return Err(PubkyError::identity(
            "local Pubky secret key does not match session public key",
        ));
    }
    grant_result(session, client_id, held).await
}

pub(super) async fn grant_result(
    session: PubkySession,
    client_id: &ClientId,
    capabilities: Capabilities,
) -> Result<PubkyGrantSession, PubkyError> {
    let grant = session
        .as_grant()
        .ok_or_else(|| PubkyError::identity("Pubky session must be grant-backed"))?;
    let secret = grant
        .export_local_secret()
        .await
        .ok_or_else(|| PubkyError::identity("cannot export a delegated Pubky grant session"))?;
    remember_session(&secret, session.clone()).await;
    Ok(PubkyGrantSession {
        session_secret: secret,
        public_key: session.info().public_key().z32(),
        client_id: client_id.to_string(),
        capabilities: capabilities.to_string(),
    })
}

/// Run every check that can refuse `auth_url` before anything reaches the
/// requester. Returns the signup to run first when no homeserver record is
/// found for the approving identity.
///
/// SECURITY: a signup URL's homeserver is chosen by the requester, and signing
/// up publishes it as the identity's homeserver. That must never replace a
/// record PKARR still holds, so signup is allowed only when the lookup, the
/// network and the PKARR caches all find no record. A record that names no
/// homeserver does not count as none, and a lookup error is never read as
/// "no record".
pub(super) async fn check_auth_approval(
    auth_url: &str,
    expected_capabilities: &str,
    client_id: &ClientId,
    signer: &PubkySigner,
) -> Result<Option<SignupGrantDeepLink>, PubkyError> {
    let details = super::auth::parse_pubky_auth_url(auth_url.to_string())?;
    let actual_client = details
        .client_id
        .ok_or_else(|| PubkyError::invalid("only Pubky grant auth URLs are supported"))?;
    let actual_caps = parse_capabilities(&details.capabilities)?;
    let expected_caps = parse_capabilities(expected_capabilities)?;
    if !same_permissions(&actual_caps, &expected_caps) {
        return Err(PubkyError::refused(format!(
            "Pubky auth URL requested capabilities `{actual_caps}`, expected `{expected_caps}`"
        )));
    }
    if actual_client != client_id.as_str() {
        return Err(PubkyError::refused(format!(
            "Pubky auth URL client ID `{actual_client}` did not match `{client_id}`"
        )));
    }
    let deep_link = DeepLink::from_str(auth_url)
        .map_err(|e| PubkyError::invalid(format!("invalid Pubky auth URL: {e}")))?;
    // The approval goes to the relay last; refuse a relay it cannot reach
    // before a signup creates the account and publishes its record.
    let signup = match deep_link {
        DeepLink::SigninGrant(signin) => {
            check_relay(&signin.params().relay)?;
            return Ok(None);
        }
        DeepLink::SignupGrant(signup) => {
            check_relay(&signup.params().relay)?;
            signup
        }
        _ => return Ok(None),
    };
    let identity = signer.public_key();
    let requested = &signup.params().homeserver;
    let mut published = published_homeserver(signer).await?;
    if published.is_some() {
        // SECURITY: the lookup answers from this client's cache while it is
        // fresh, so a move made from another device would go unseen; the
        // newest record of the network and the caches decides, as for signup.
        return match ensure_newest_record_names(&get_pubky()?, &identity, requested).await? {
            Some(_) => Ok(None),
            None => Err(PubkyError::identity(
                "Pubky identity record names no homeserver; sign up with a trusted homeserver instead of approving a signup request",
            )),
        };
    }
    // SECURITY: read the caches before the network is asked; the network
    // can return an older record that names no homeserver, which this
    // client then caches and which hides relay caches.
    ensure_homeserver_record_absent(&identity).await?;
    // SECURITY: the lookup answers from this client's cache while the
    // cached record is fresh; "no record" only counts once the network
    // was asked.
    if refresh_identity_record(&identity).await? {
        published = published_homeserver(signer).await?;
    }
    match published {
        Some(published) if published == *requested => Ok(None),
        Some(published) => Err(PubkyError::refused(format!(
            "Pubky auth URL signup homeserver `{}` did not match published homeserver `{}`",
            requested.z32(),
            published.z32(),
        ))),
        None => {
            // SECURITY: read the caches again right before signing up.
            if ensure_homeserver_record_absent(&identity).await? {
                return Err(PubkyError::identity(
                    "Pubky identity record names no homeserver; sign up with a trusted homeserver instead of approving a signup request",
                ));
            }
            Ok(Some(signup))
        }
    }
}

/// Accept only an absolute HTTP(S) relay URL, as the companion claim does.
pub(super) fn check_relay(relay: &url::Url) -> Result<(), PubkyError> {
    if !matches!(relay.scheme(), "http" | "https") || relay.host_str().is_none() {
        return Err(PubkyError::invalid(
            "Pubky auth URL relay must be an absolute HTTP(S) URL",
        ));
    }
    Ok(())
}

/// Approve an auth URL that passed [`check_auth_approval`], running its signup first.
pub(super) async fn approve_checked_auth(
    signer: &PubkySigner,
    auth_url: &str,
    signup: Option<SignupGrantDeepLink>,
) -> Result<(), PubkyError> {
    if let Some(signup) = signup {
        let params = signup.params();
        // SECURITY: the check in `check_auth_approval` ran before the companion
        // claim crossed the relay; another device may have published since.
        if !signup_still_needed(&signer.public_key(), &params.homeserver).await? {
            return signer
                .approve_auth(auth_url)
                .await
                .map_err(|e| retryable_or_identity("approve Pubky auth flow", e));
        }
        if let Err(e) = signer
            .signup(&params.homeserver, params.signup_token.as_deref())
            .await
        {
            // The requester chose this homeserver, so its claim that the
            // account exists is no reason to publish it as the identity's.
            if is_signup_code_rejection(&e) {
                return Err(PubkyError::SignupCodeRejected);
            }
            let context = if server_status(&e) == Some(409) {
                "requested Pubky homeserver reported an existing account; restore the homeserver record with sign-up"
            } else {
                "sign up Pubky identity"
            };
            return Err(PubkyError::identity(describe(context, &e)));
        }
    }
    signer
        .approve_auth(auth_url)
        .await
        .map_err(|e| retryable_or_identity("approve Pubky auth flow", e))
}

/// Read the identity's newest record again right before an approved signup.
/// Returns whether the signup still has to run.
///
/// This narrows the window to the signup request itself: pubky 0.16.2 publishes
/// the homeserver after its signup without a compare-and-swap, and PKARR has
/// none for a record that does not exist yet.
async fn signup_still_needed(
    identity: &PublicKey,
    requested: &PublicKey,
) -> Result<bool, PubkyError> {
    let client = get_pubky()?.client().clone();
    let pkarr = client.pkarr();
    // Read the caches before network resolution can refresh them.
    let cached = pkarr.resolve(identity, ResolvePolicy::CacheOnly).await;
    let network = pkarr.resolve(identity, ResolvePolicy::NetworkOnly).await;
    signup_decision(
        newest_record_for_signup(network, cached)?.as_ref(),
        requested,
    )
}

/// Whether an approved signup on `requested` still has to run, given the
/// identity's newest record: no record signs up; a record naming `requested`
/// needs no signup; any other record refuses, as `check_auth_approval` would.
pub(super) fn signup_decision(
    newest: Option<&pubky::pkarr::SignedPacket>,
    requested: &PublicKey,
) -> Result<bool, PubkyError> {
    let Some(record) = newest else {
        return Ok(true);
    };
    match record_homeserver(record) {
        Some(published) if PublicKey::try_from_z32(&published).ok().as_ref() == Some(requested) => {
            Ok(false)
        }
        Some(published) => Err(PubkyError::refused(format!(
            "Pubky auth URL signup homeserver `{}` did not match published homeserver `{published}`",
            requested.z32(),
        ))),
        None => Err(PubkyError::identity(
            "Pubky identity record names no homeserver; sign up with a trusted homeserver instead of approving a signup request",
        )),
    }
}

/// Whether the newest record of `identity`, on the network or in the PKARR
/// caches, names no homeserver, also when there is no record. Fails when the
/// network gave no answer.
async fn names_no_homeserver(pubky: &Pubky, identity: &PublicKey) -> Result<bool, PubkyError> {
    let client = pubky.client().clone();
    let pkarr = client.pkarr();
    // Read the caches before network resolution can refresh them.
    let cached = pkarr.resolve(identity, ResolvePolicy::CacheOnly).await;
    let network = pkarr.resolve(identity, ResolvePolicy::NetworkOnly).await;
    Ok(newest_record_for_signup(network, cached)?
        .as_ref()
        .and_then(record_homeserver)
        .is_none())
}

/// Whether the PKARR caches answer that they have no record of `identity`.
async fn caches_hold_no_record(pubky: &Pubky, identity: &PublicKey) -> Result<bool, PubkyError> {
    Ok(matches!(
        pubky
            .client()
            .pkarr()
            .resolve(identity, ResolvePolicy::CacheOnly)
            .await,
        Err(ResolveError::NotFound)
    ))
}

/// Fail unless signing up on `requested` keeps the identity's published homeserver.
///
/// SECURITY: runs before the signup and its 409 republish, so on a mismatch
/// nothing reaches the homeserver and nothing is published. Unlike approval, a
/// record that names no homeserver counts as none: the caller chose this
/// homeserver, and signing up is how such a record is restored.
async fn ensure_sign_up_keeps_homeserver(
    pubky: &Pubky,
    signer: &PubkySigner,
    requested: &PublicKey,
) -> Result<(), PubkyError> {
    ensure_newest_record_names(pubky, &signer.public_key(), requested)
        .await
        .map(drop)
}

/// Fail when the newest identity record found on the network or in the PKARR
/// caches names a homeserver other than `requested`. Returns that record when
/// it names `requested`; `None` means no record or one without a homeserver.
///
/// Either source alone can hold an older record than the other: a cached record
/// may predate a move made from another device, and a relay may still answer
/// with a record older than one this client already saw.
async fn ensure_newest_record_names(
    pubky: &Pubky,
    identity: &PublicKey,
    requested: &PublicKey,
) -> Result<Option<pubky::pkarr::SignedPacket>, PubkyError> {
    let client = pubky.client().clone();
    let pkarr = client.pkarr();
    // Read the caches before network resolution can refresh them.
    let cached = pkarr.resolve(identity, ResolvePolicy::CacheOnly).await;
    let network = pkarr.resolve(identity, ResolvePolicy::NetworkOnly).await;
    let newest = newest_record_for_signup(network, cached)?;
    match newest.as_ref().and_then(record_homeserver) {
        Some(published)
            if PublicKey::try_from_z32(&published).ok().as_ref() != Some(requested) =>
        {
            Err(PubkyError::refused(format!(
                "Pubky signup homeserver `{}` did not match published homeserver `{published}`; sign in instead",
                requested.z32(),
            )))
        }
        Some(_) => Ok(newest),
        None => Ok(None),
    }
}

/// The newest identity record of the network's and the caches' answers, or
/// `None` when neither has one. Fails when the network gave no answer: the
/// cache alone may hold an older record than the one the network has.
pub(super) fn newest_record_for_signup(
    network: Result<pubky::pkarr::SignedPacket, ResolveError>,
    cached: Result<pubky::pkarr::SignedPacket, ResolveError>,
) -> Result<Option<pubky::pkarr::SignedPacket>, PubkyError> {
    let failed = |e: ResolveError| retryable_or_identity("resolve Pubky identity record", e.into());
    let network = match network {
        Err(e @ (ResolveError::NotFound | ResolveError::InvalidSignedPacket { .. })) => Err(e),
        Err(e) => return Err(failed(e)),
        network => network,
    };
    match newest_identity_packet(network, cached) {
        Ok(packet) => Ok(Some(packet)),
        Err(ResolveError::NotFound) => Ok(None),
        Err(e) => Err(failed(e)),
    }
}

/// The `_pubky` target an identity record names, as written.
pub(super) fn record_homeserver(packet: &pubky::pkarr::SignedPacket) -> Option<String> {
    use pubky::pkarr::dns::rdata::RData;
    packet
        .resource_records("_pubky")
        .find_map(|record| match &record.rdata {
            RData::SVCB(svcb) => Some(svcb.target.to_string()),
            RData::HTTPS(https) => Some(https.0.target.to_string()),
            _ => None,
        })
}

/// Create the account on `homeserver`, or republish the homeserver record when
/// the homeserver already has it. `true` when this call created the account.
async fn ensure_pubky_account(
    signer: &PubkySigner,
    homeserver: &PublicKey,
    signup_code: Option<&str>,
) -> Result<bool, PubkyError> {
    match signer.signup(homeserver, signup_code).await {
        Ok(()) => Ok(true),
        Err(e) if server_status(&e) == Some(409) => {
            // Another device may have moved the identity since the check before
            // the signup; never point it back at this homeserver.
            match ensure_newest_record_names(&get_pubky()?, &signer.public_key(), homeserver)
                .await?
            {
                // Rebroadcast unchanged: a record signed now would be newer
                // than a move another device published meanwhile.
                Some(record) => get_pubky()?
                    .client()
                    .pkarr()
                    .publish(&record)
                    .await
                    .map(|_| false)
                    .map_err(|e| signup_error("restore Pubky homeserver record", e.into())),
                // No record names a homeserver to keep. The check above runs
                // right before this publish; PKARR offers no compare-and-swap
                // for it, so a move published in between is not seen.
                None => signer
                    .pkdns()
                    .publish_homeserver_force(Some(homeserver))
                    .await
                    .map(|()| false)
                    .map_err(|e| signup_error("restore Pubky homeserver record", e)),
            }
        }
        Err(e) => Err(signup_error("sign up Pubky identity", e)),
    }
}

fn signup_error(context: &str, err: pubky::Error) -> PubkyError {
    if is_signup_code_rejection(&err) {
        PubkyError::SignupCodeRejected
    } else {
        retryable_or_identity(context, err)
    }
}

/// The homeserver the signer's identity record names, read cache first.
async fn published_homeserver(signer: &PubkySigner) -> Result<Option<PublicKey>, PubkyError> {
    signer
        .pkdns()
        .get_homeserver()
        .await
        .map_err(|e| PubkyError::identity(describe("resolve Pubky homeserver record", &e)))
}

/// Ask the network for the identity record, bypassing this client's cache, and
/// return whether it holds one. A newer record replaces the cached one.
async fn refresh_identity_record(identity: &PublicKey) -> Result<bool, PubkyError> {
    match get_pubky()?
        .client()
        .pkarr()
        .resolve(identity, ResolvePolicy::NetworkOnly)
        .await
    {
        Ok(_) => Ok(true),
        Err(ResolveError::NotFound) => Ok(false),
        Err(e) => Err(PubkyError::identity(describe(
            "resolve Pubky identity record",
            &e.into(),
        ))),
    }
}

/// Whether the identity behind a grant session names the session's homeserver
/// now. A session keeps answering at a homeserver that the identity has left.
///
/// The identity record is fetched past every cache. `false` when it names
/// another homeserver or none, or when a newer record in the caches does. When
/// it can't be fetched, isn't found or its signature doesn't verify, the call
/// fails with [`PubkyError::Transport`]: nothing then shows where the identity
/// is.
///
/// This reads only the record, so it doesn't show whether the homeserver still
/// accepts the session. A cookie session secret names no homeserver and is
/// refused with [`PubkyError::Identity`].
pub async fn pubky_session_is_current(session_secret: String) -> Result<bool, PubkyError> {
    let session_secret = Zeroizing::new(session_secret);
    let (grant, homeserver) = read_grant(&session_secret)?;
    let client = get_pubky()?.client().clone();
    let identity = PubkySession::from_grant_credential(client.clone(), grant).public_key();
    let pkarr = client.pkarr();
    // Right after a move the network can still answer with the record before it,
    // and another call can see the move while this one waits for the network.
    let before = pkarr.resolve(&identity, ResolvePolicy::CacheOnly).await;
    let fetched = pkarr
        .resolve(&identity, ResolvePolicy::NetworkOnly)
        .await
        .map_err(|e| retryable_or_identity("resolve Pubky identity record", e.into()))?;
    let after = pkarr.resolve(&identity, ResolvePolicy::CacheOnly).await;
    let mut newest = &fetched;
    for cached in [&before, &after].into_iter().flatten() {
        if cached.more_recent_than(newest) {
            newest = cached;
        }
    }
    let names_homeserver = |record: &pubky::pkarr::SignedPacket| {
        record_homeserver(record)
            .and_then(|z32| PublicKey::try_from_z32(&z32).ok())
            .is_some_and(|named| named == homeserver)
    };
    Ok(names_homeserver(&fetched) && names_homeserver(newest))
}

/// Rebroadcast the newest signed identity record of `public_key` found on the
/// network or in the PKARR caches, without changing or signing it.
///
/// Returns `true` once a publishing backend accepted it, or `false` when no
/// record was found; a missing record is never rebuilt. Needs no secret key or
/// session. A newer record the network reports as invalid is not overwritten.
pub async fn pubky_republish_identity(public_key: String) -> Result<bool, PubkyError> {
    let public_key = parse_public_key(&public_key)?;
    let client = get_pubky()?.client().clone();
    let pkarr = client.pkarr();
    // Read the caches before network resolution can refresh them.
    let cached = pkarr.resolve(&public_key, ResolvePolicy::CacheOnly).await;
    let network = pkarr.resolve(&public_key, ResolvePolicy::NetworkOnly).await;
    let packet = match newest_identity_packet(network, cached) {
        Ok(packet) => packet,
        Err(ResolveError::NotFound) => return Ok(false),
        Err(e) => {
            return Err(retryable_or_identity(
                "resolve Pubky identity record",
                e.into(),
            ))
        }
    };
    pkarr
        .publish(&packet)
        .await
        .map_err(|e| retryable_or_identity("republish Pubky identity record", e.into()))?;
    Ok(true)
}

pub(super) fn newest_identity_packet(
    network: Result<pubky::pkarr::SignedPacket, ResolveError>,
    cached: Result<pubky::pkarr::SignedPacket, ResolveError>,
) -> Result<pubky::pkarr::SignedPacket, ResolveError> {
    match (network, cached) {
        (Ok(network), Ok(cached)) if cached.more_recent_than(&network) => Ok(cached),
        (Err(ResolveError::InvalidSignedPacket { seq }), Ok(cached))
            if !u64::try_from(seq).is_ok_and(|seq| cached.timestamp().as_u64() < seq) =>
        {
            Ok(cached)
        }
        (Err(err @ ResolveError::InvalidSignedPacket { .. }), _) => Err(err),
        (Ok(packet), _) | (_, Ok(packet)) => Ok(packet),
        (Err(ResolveError::NotFound), Err(err)) | (Err(err), _) => Err(err),
    }
}

/// Fail when the PKARR caches still hold a homeserver record for `identity`.
/// Returns whether they hold a record for it that names no homeserver.
async fn ensure_homeserver_record_absent(identity: &PublicKey) -> Result<bool, PubkyError> {
    match get_pubky()?
        .client()
        .pkarr()
        .resolve(identity, ResolvePolicy::CacheOnly)
        .await
    {
        Ok(record) if record.resource_records("_pubky").next().is_some() => Err(
            PubkyError::identity(
                "Pubky homeserver record no longer resolves; republish it (pubky_republish_identity) before approving a signup request",
            ),
        ),
        Ok(_) => Ok(true),
        Err(ResolveError::NotFound) => Ok(false),
        Err(e) => Err(PubkyError::identity(describe(
            "resolve Pubky identity record",
            &e.into(),
        ))),
    }
}

/// Capabilities a bare grant (`af` absent) can carry: encryption-key
/// permissions (`:e`) need a signed approval, which these flows do not use.
pub(super) fn parse_grant_capabilities(value: &str) -> Result<Capabilities, PubkyError> {
    let capabilities = parse_capabilities(value)?;
    if capabilities.iter().any(Capability::grants_encryption_keys) {
        return Err(PubkyError::InvalidCapabilities {
            reason: "Pubky grants here cannot carry encryption-key permissions".into(),
        });
    }
    Ok(capabilities)
}

pub(super) fn parse_capabilities(value: &str) -> Result<Capabilities, PubkyError> {
    let mut capabilities = Vec::new();
    for entry in value.split(',').map(str::trim) {
        if entry.is_empty() {
            return Err(PubkyError::InvalidCapabilities {
                reason: "Pubky capabilities must not contain empty entries".into(),
            });
        }
        let capability =
            Capability::try_from(entry).map_err(|e| PubkyError::InvalidCapabilities {
                reason: format!("invalid Pubky capability: {e}"),
            })?;
        capabilities.push(capability);
    }
    Ok(Capabilities::from(capabilities).normalize())
}

pub(super) fn parse_client_id(value: &str) -> Result<ClientId, PubkyError> {
    ClientId::new(value).map_err(|e| PubkyError::invalid(format!("invalid Pubky client ID: {e}")))
}

/// Whether `held` covers every capability in `required`: each required action
/// on a scope is held on that scope or on a directory above it.
pub(super) fn covers(held: &Capabilities, required: &Capabilities) -> bool {
    required.as_slice().iter().all(|required| {
        let child = required.scope().as_str();
        required.actions().iter().all(|action| {
            held.as_slice().iter().any(|held| {
                let parent = held.scope().as_str();
                (parent == child || (parent.ends_with('/') && child.starts_with(parent)))
                    && held.actions().contains(action)
            })
        })
    })
}

/// Whether two capability sets grant the same permissions, in any order.
pub(super) fn same_permissions(a: &Capabilities, b: &Capabilities) -> bool {
    covers(a, b) && covers(b, a)
}

pub(super) fn session_capabilities(session: &PubkySession) -> Capabilities {
    Capabilities::from(session.info().capabilities().to_vec()).normalize()
}

pub(super) async fn validate_grant_client(
    session: &PubkySession,
    client_id: &ClientId,
) -> Result<(), PubkyError> {
    let grant = session
        .as_grant()
        .ok_or_else(|| PubkyError::identity("Pubky session must be grant-backed"))?;
    let actual = grant.session_info().await.client_id;
    if actual != *client_id {
        return Err(PubkyError::identity(format!(
            "Pubky grant client ID `{actual}` did not match `{client_id}`"
        )));
    }
    Ok(())
}

fn validate_local_key(session: &PubkySession, secret_key_hex: &str) -> Result<(), PubkyError> {
    if keypair_from_hex(secret_key_hex)?.public_key() != *session.info().public_key() {
        return Err(PubkyError::identity(
            "local Pubky secret key does not match session public key",
        ));
    }
    Ok(())
}

/// pubky-homeserver 0.16.2's answers for a grant it already ended.
pub(super) const INACTIVE_GRANT_MESSAGES: [&str; 3] = [
    "Grant has been revoked",
    "Grant has expired",
    "Invalid grant: grant has expired",
];

/// Whether the homeserver reports the grant revoked or expired.
pub(super) fn is_inactive_grant(err: &pubky::Error) -> bool {
    match err {
        pubky::Error::Request(pubky::errors::RequestError::Server { status, message }) => {
            status.as_u16() == 401 && INACTIVE_GRANT_MESSAGES.contains(&message.trim())
        }
        _ => false,
    }
}

/// Whether pubky refused a stored grant past its expiry on this device's
/// clock, before asking the homeserver (pubky 0.16.2
/// `GrantCredential::restore_material`).
pub(super) fn is_locally_expired_grant(err: &pubky::Error) -> bool {
    matches!(
        err,
        pubky::Error::Authentication(pubky::errors::AuthError::Validation(message))
            if message == "stored grant credential has expired"
    )
}

/// Whether the homeserver refused the signup code as missing, malformed,
/// unknown or already used.
///
/// The bodies are pubky-homeserver 0.16.2's (`client_server/auth/grant/
/// error_mapping.rs`, `routes.rs`). SECURITY: status alone is not enough; the
/// same 400 and 401 report clock skew or a failed proof of possession, which a
/// new code cannot fix, and reading those as a refused code could make a
/// wallet discard a valid single-use code.
pub(super) fn is_signup_code_rejection(err: &pubky::Error) -> bool {
    let pubky::Error::Request(pubky::errors::RequestError::Server { status, message }) = err else {
        return false;
    };
    let message = message.trim();
    match status.as_u16() {
        400 => message == "Token required" || message.starts_with("Invalid signup token format"),
        401 => matches!(message, "Invalid token" | "Token already used"),
        _ => false,
    }
}
