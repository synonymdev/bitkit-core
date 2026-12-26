//! Legacy cookie-session helpers. Grant sessions live in `grant.rs`.
#![allow(deprecated)]

use pubky::{Pubky, PubkyResource, PubkySession, PublicKey, ResourcePath};

use super::client::{get_pubky, with_session};
use super::errors::{is_not_found, PubkyError};
use super::grant::grant_homeserver;
use super::keys::keypair_from_hex;
use super::resolve::{
    decode_pubky_uri, directory_page, list_url, read_page, read_response, MAX_PUBKY_FILE_BYTES,
};

/// Entries asked for in each page of [`pubky_session_list_files`], the most a
/// homeserver gives. The pages are read one after the other, so few are fast.
const LIST_PAGE_LIMIT: u16 = 1_000;
/// Pages after which [`pubky_session_list_files`] fails. Directories may grow
/// for years, so this only stops a homeserver whose listing never ends.
const LIST_MAX_PAGES: usize = 1_000;
/// Bytes of names after which [`pubky_session_list_files`] fails, so that long
/// names on that many pages can't fill the memory.
const LIST_MAX_NAME_BYTES: usize = 64 * 1024 * 1024;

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
        renew_grant(&session).await?;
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

/// Renew a grant session's bearer when it is due, so a 404 from the read
/// that follows is the file's own and not the renewal's (an unknown user).
pub(super) async fn renew_grant(session: &PubkySession) -> Result<(), PubkyError> {
    match session.as_grant() {
        Some(grant) => grant.refresh_if_needed().await.map_err(grant_refresh_error),
        None => Ok(()),
    }
}

/// A failed grant renewal: [`PubkyError::Transport`] when retrying may help,
/// else a refused session, a 404 included.
pub(super) fn grant_refresh_error(err: pubky::Error) -> PubkyError {
    super::errors::retryable_or_identity("renew Pubky grant session", err)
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

/// The names of all files directly in `dir_path`, read through the user's
/// session, so `/priv/` directories can be listed too. `dir_path` must end with
/// `/`. Directories in it are left out.
///
/// The names come from every page of the listing, or the call fails, as it does
/// after 1,000 pages of up to 1,000 entries or 64 MiB of names: a list is never
/// cut off. It is empty only when the homeserver answers that the directory is
/// missing or holds no file. A refusal is [`PubkyError::Identity`] with HTTP
/// 401 or 403 in its reason, or [`PubkyError::AuthFailed`] when the homeserver
/// refuses to restore the session, which says nothing about the directory.
///
/// The list isn't a snapshot: a file written or deleted while the pages are
/// read can be missing. Accepts cookie and grant session secrets.
pub async fn pubky_session_list_files(
    session_secret: String,
    dir_path: String,
) -> Result<Vec<String>, PubkyError> {
    list_files(
        &session_secret,
        &dir_path,
        LIST_MAX_PAGES,
        LIST_MAX_NAME_BYTES,
    )
    .await
}

/// [`pubky_session_list_files`] of at most `max_pages` pages and
/// `max_name_bytes` of names.
pub(super) async fn list_files(
    session_secret: &str,
    dir_path: &str,
    max_pages: usize,
    max_name_bytes: usize,
) -> Result<Vec<String>, PubkyError> {
    const CONTEXT: &str = "list Pubky directory";
    plain_session_path(dir_path)?;
    if !dir_path.ends_with('/') {
        return Err(PubkyError::invalid(format!(
            "{CONTEXT}: path must end with /"
        )));
    }
    with_session(session_secret, |session| async move {
        let invalid = |e: pubky::Error| PubkyError::invalid(format!("{CONTEXT}: {e}"));
        let directory = PubkyResource::new(session.public_key(), dir_path).map_err(invalid)?;
        // One for the whole list: an identity that moves meanwhile must not get
        // the files of two homeservers in it.
        let homeserver = session_homeserver(&session, session_secret, CONTEXT).await?;
        let mut files = Vec::new();
        let mut name_bytes = 0;
        let mut last: Option<PubkyResource> = None;
        // Homeservers may return short pages, so only an empty one ends the
        // list, one request after the last page.
        for _ in 0..=max_pages {
            let cursor = last.as_ref();
            let entries = session_page(
                &session,
                session_secret,
                &homeserver,
                &directory,
                cursor,
                CONTEXT,
            )
            .await?;
            let Some(next) = entries.last().cloned() else {
                return Ok(files);
            };
            for uri in directory_page(&directory, cursor, LIST_PAGE_LIMIT, entries)? {
                let uri = decode_pubky_uri(&uri, CONTEXT)?;
                // A directory ends with `/`, which leaves no name.
                if let Some(name) = uri.rsplit('/').next().filter(|name| !name.is_empty()) {
                    name_bytes += name.len();
                    if name_bytes > max_name_bytes {
                        return Err(PubkyError::invalid(format!(
                            "{CONTEXT}: names exceeded {max_name_bytes} bytes"
                        )));
                    }
                    files.push(name.to_string());
                }
            }
            last = Some(next);
        }
        Err(PubkyError::invalid(format!(
            "{CONTEXT}: listing exceeded {max_pages} pages"
        )))
    })
    .await
}

/// The homeserver of a session: the one its grant names, which renews its
/// bearer too, or for a cookie session the one its identity names now.
async fn session_homeserver(
    session: &PubkySession,
    session_secret: &str,
    context: &str,
) -> Result<PublicKey, PubkyError> {
    if session.as_grant().is_some() {
        return grant_homeserver(session_secret);
    }
    Pubky::with_client(session.client().clone())
        .get_homeserver_of(&session.public_key())
        .await
        .map_err(|e| session_read_error(context, e))?
        .ok_or_else(|| PubkyError::transport(format!("{context}: no homeserver found")))
}

/// One shallow page of a directory at `homeserver` after the entry `last`, read
/// through the session, or an empty page when the directory is missing.
///
/// pubky's own list call can renew the grant with its request, and a 404 to
/// that would read as a missing directory. This sends the credentials that are
/// there after [`renew_grant`], so every answer is the listing's own.
async fn session_page(
    session: &PubkySession,
    session_secret: &str,
    homeserver: &PublicKey,
    directory: &PubkyResource,
    last: Option<&PubkyResource>,
    context: &str,
) -> Result<Vec<PubkyResource>, PubkyError> {
    let failed = |e| session_read_error(context, e);
    // Due in the middle of a long list too.
    renew_grant(session).await?;
    // The homeserver expects a decoded storage cursor.
    let last = last.map(PubkyResource::to_pubky_url);
    let cursor = last
        .as_deref()
        .map(|last| decode_pubky_uri(last, context))
        .transpose()?;
    let mut url = list_url(directory, cursor.as_deref(), LIST_PAGE_LIMIT, context)?;
    // The identity's own address would be looked up again for every page.
    url.set_host(Some(&homeserver.z32()))
        .map_err(|e| PubkyError::invalid(format!("{context}: {e}")))?;
    let request = session
        .client()
        .request_async(pubky::Method::GET, url)
        .await
        .map_err(failed)?;
    let request = match session.as_grant() {
        Some(grant) => request.bearer_auth(grant.current_bearer().await),
        // The secret of a cookie session is the cookie's name and value.
        None => request.header(
            reqwest13::header::COOKIE,
            session_secret.replacen(':', "=", 1),
        ),
    };
    let response = request.send().await.map_err(|e| failed(e.into()))?;
    let status = response.status();
    if status.is_success() {
        return read_page(response, LIST_PAGE_LIMIT, context).await;
    }
    // Never read an error body.
    let message = String::new();
    let error = pubky::Error::from(pubky::errors::RequestError::Server { status, message });
    // After the first page the names read so far would be a cut list.
    if last.is_none() && is_not_found(&error) {
        return Ok(Vec::new());
    }
    Err(failed(error))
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
