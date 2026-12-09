//! Legacy cookie-session helpers. Grant sessions live in `grant.rs`.
#![allow(deprecated)]

use pubky::{PubkySession, PublicKey, ResourcePath};

use super::client::{get_pubky, with_session};
use super::errors::{is_not_found, PubkyError};
use super::keys::keypair_from_hex;
use super::resolve::{read_response, MAX_PUBKY_FILE_BYTES};

pub(super) fn export_cookie_secret(session: &PubkySession) -> Result<String, PubkyError> {
    session
        .as_cookie()
        .and_then(|cookie| cookie.export_secret())
        .ok_or_else(|| PubkyError::AuthFailed {
            reason: "Pubky session has no exportable cookie secret".into(),
        })
}

/// Sign up on a homeserver and return the session secret (`"<pubkey_z32>:<cookie>"`).
pub async fn pubky_sign_up(
    secret_key_hex: String,
    homeserver_public_key_z32: String,
    signup_code: Option<String>,
) -> Result<String, PubkyError> {
    let kp = keypair_from_hex(&secret_key_hex)?;

    let homeserver_pk =
        PublicKey::try_from_z32(&homeserver_public_key_z32).map_err(|e| PubkyError::KeyError {
            reason: e.to_string(),
        })?;

    let signer = get_pubky()?.signer(kp);

    let session = signer
        .signup_cookie(&homeserver_pk, signup_code.as_deref())
        .await
        .map_err(|e| PubkyError::AuthFailed {
            reason: e.to_string(),
        })?;

    export_cookie_secret(&session)
}

/// Re-authenticate with an existing secret key and return a new session secret.
pub async fn pubky_sign_in(secret_key_hex: String) -> Result<String, PubkyError> {
    let kp = keypair_from_hex(&secret_key_hex)?;

    let signer = get_pubky()?.signer(kp);

    let session = signer
        .signin_cookie()
        .await
        .map_err(|e| PubkyError::AuthFailed {
            reason: e.to_string(),
        })?;

    export_cookie_secret(&session)
}

/// Write content to a path on the user's homeserver using their session.
///
/// Accepts cookie and grant session secrets.
pub async fn pubky_session_put(
    session_secret: String,
    path: String,
    content: Vec<u8>,
) -> Result<(), PubkyError> {
    // Shared, so a retry after a replaced bearer sends it again without a copy.
    let content = bytes::Bytes::from(content);
    let (path, content) = (&path, &content);
    with_session(&session_secret, |session| async move {
        session
            .storage()
            .put(path.as_str(), content.clone())
            .await
            .map(|_| ())
            .map_err(|e| session_error(e, |reason| PubkyError::WriteFailed { reason }))
    })
    .await
}

/// Read a file of at most `max_bytes` (capped at 5 MiB) through the user's
/// session, so `/priv/` paths can be read too.
///
/// Returns `None` only when the homeserver answers that the file is missing; a
/// refused session or path is an error. A path with characters that need
/// percent-encoding is refused: pubky 0.16.2 encodes session paths twice, so it
/// would read another file. Accepts cookie and grant session secrets.
pub async fn pubky_session_get(
    session_secret: String,
    path: String,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, PubkyError> {
    const CONTEXT: &str = "read Pubky file";
    let max_bytes = max_bytes.min(MAX_PUBKY_FILE_BYTES) as usize;
    plain_session_path(&path)?;
    let path = &path;
    with_session(&session_secret, |session| async move {
        // Renew the grant's bearer first, so a 404 below is the file's own.
        if let Some(grant) = session.as_grant() {
            grant
                .refresh_if_needed()
                .await
                .map_err(grant_refresh_error)?;
        }
        match session.storage().get(path.as_str()).await {
            Ok(response) => read_response(response, max_bytes, CONTEXT).await,
            Err(e) if is_not_found(&e) => Ok(None),
            Err(e) => Err(session_read_error(CONTEXT, e)),
        }
    })
    .await
}

/// Refuse a session path pubky 0.16.2 would change by encoding it twice.
pub(super) fn plain_session_path(path: &str) -> Result<(), PubkyError> {
    let invalid = |e: pubky::Error| PubkyError::invalid(format!("Pubky path: {e}"));
    let once = ResourcePath::parse(path).map_err(invalid)?;
    if ResourcePath::parse(once.as_str()).map_err(invalid)? != once {
        return Err(PubkyError::invalid(
            "Pubky path must hold only characters that need no percent-encoding",
        ));
    }
    Ok(())
}

/// A failed grant renewal: a rejection or an unknown user (404) as a refused
/// session, a failure worth retrying as [`PubkyError::Transport`].
pub(super) fn grant_refresh_error(err: pubky::Error) -> PubkyError {
    const CONTEXT: &str = "renew Pubky grant session";
    let describe = || super::errors::describe(CONTEXT, &err);
    match super::errors::server_status(&err) {
        Some(401 | 403 | 404) => PubkyError::identity(describe()),
        _ if super::errors::is_retryable(&err) => PubkyError::transport(describe()),
        _ => PubkyError::FetchFailed { reason: describe() },
    }
}

/// Delete a resource at path on the user's homeserver.
///
/// Accepts cookie and grant session secrets.
pub async fn pubky_session_delete(session_secret: String, path: String) -> Result<(), PubkyError> {
    let path = &path;
    with_session(&session_secret, |session| async move {
        session
            .storage()
            .delete(path.as_str())
            .await
            .map(|_| ())
            .map_err(|e| {
                session_error(e, |reason| PubkyError::WriteFailed {
                    reason: format!("delete failed: {reason}"),
                })
            })
    })
    .await
}

/// Sign in with a secret key and write content in one shot (e.g., redirect.json on old identity).
pub async fn pubky_put_with_secret_key(
    secret_key_hex: String,
    path: String,
    content: Vec<u8>,
) -> Result<(), PubkyError> {
    let kp = keypair_from_hex(&secret_key_hex)?;

    let signer = get_pubky()?.signer(kp);

    let session = signer
        .signin_cookie()
        .await
        .map_err(|e| PubkyError::AuthFailed {
            reason: e.to_string(),
        })?;

    session
        .storage()
        .put(path.as_str(), content)
        .await
        .map_err(|e| PubkyError::WriteFailed {
            reason: e.to_string(),
        })?;

    Ok(())
}

/// List resources in a directory on the user's homeserver. `dir_path` must end with `/`.
///
/// Accepts cookie and grant session secrets.
pub async fn pubky_session_list(
    session_secret: String,
    dir_path: String,
) -> Result<Vec<String>, PubkyError> {
    let dir_path = &dir_path;
    with_session(&session_secret, |session| async move {
        let entries = session
            .storage()
            .list(dir_path.as_str())
            .map_err(|e| PubkyError::FetchFailed {
                reason: e.to_string(),
            })?
            .send()
            .await
            .map_err(|e| session_error(e, |reason| PubkyError::FetchFailed { reason }))?;
        Ok(entries.iter().map(|e| e.to_pubky_url()).collect())
    })
    .await
}

/// A failed session read: a rejection as [`session_error`] maps it, a failure
/// worth retrying as [`PubkyError::Transport`], else
/// [`PubkyError::FetchFailed`]. The message names neither the URL nor the
/// homeserver's answer.
pub(super) fn session_read_error(context: &str, err: pubky::Error) -> PubkyError {
    match super::errors::server_status(&err) {
        Some(401 | 403) => session_error(err, |reason| PubkyError::FetchFailed { reason }),
        _ if super::errors::is_retryable(&err) => {
            PubkyError::transport(super::errors::describe(context, &err))
        }
        _ => PubkyError::FetchFailed {
            reason: super::errors::describe(context, &err),
        },
    }
}

/// [`PubkyError::Identity`] when the homeserver rejected the session (401,
/// 403), else `other` with the error's message.
///
/// Only a rejection lets [`with_session`] restore the session and repeat the
/// call: another failure may come after the homeserver applied a write.
pub(super) fn session_error(
    err: pubky::Error,
    other: impl FnOnce(String) -> PubkyError,
) -> PubkyError {
    match super::errors::server_status(&err) {
        Some(401 | 403) => {
            PubkyError::identity(super::errors::describe("Pubky session rejected", &err))
        }
        _ => other(err.to_string()),
    }
}
