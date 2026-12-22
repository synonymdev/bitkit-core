//! Ending the grants an app holds for one path, when the user disconnects it.

// A cookie session has the root right and leaves no grant behind.
#![allow(deprecated)]

use std::time::Duration;

use pubky::{Capability, GrantManager, PubkySession, PubkySigner};

use super::client::get_pubky;
use super::errors::{describe, is_retryable, retryable_or_identity, PubkyError};
use super::keys::keypair_from_hex;

const SIGN_OUT_MAX_ATTEMPTS: usize = 3;
const SIGN_OUT_RETRY_DELAY: Duration = Duration::from_millis(500);

/// End every active grant of the identity that names `path`, and return how
/// many ended.
///
/// A grant names `path` when the path of one of its capabilities equals it,
/// whatever the actions and whatever else the grant names. A grant that only
/// covers `path` through a folder above it, root included, belongs to an app
/// with wider rights, such as the wallet itself, and is never ended.
///
/// `path` must be absolute and canonical, without actions, and not `/`
/// ([`PubkyError::InvalidInput`]). When ending one grant fails, the others are
/// still tried and the first failure is returned: call again to finish. Once
/// all have ended, a call returns 0. Signs in with a session of its own, which
/// adds no grant, and signs it out at the end.
pub async fn pubky_revoke_grants_for_path(
    secret_key_hex: String,
    path: String,
) -> Result<u32, PubkyError> {
    let signer = get_pubky()?.signer(keypair_from_hex(&secret_key_hex)?);
    revoke_grants_for_path(&signer, &path).await
}

pub(super) async fn revoke_grants_for_path(
    signer: &PubkySigner,
    path: &str,
) -> Result<u32, PubkyError> {
    // Grants list their paths in the canonical form this check requires.
    let named = Capability::read(path)
        .map_err(|e| PubkyError::invalid(format!("invalid Pubky grant path: {e}")))?;
    if named.scope().is_root() {
        return Err(PubkyError::invalid("Pubky grant path must not be the root"));
    }
    let session = signer
        .signin_cookie()
        .await
        .map_err(|e| retryable_or_identity("sign in to end Pubky grants", e))?;
    let result = revoke_named_grants(&GrantManager::new(&session), path).await;
    sign_out(session).await;
    result
}

/// Sign out the session of one call, trying again while the failure may pass.
/// A failure is only logged: the grants have been dealt with by then.
async fn sign_out(mut session: PubkySession) {
    for attempt in 1..=SIGN_OUT_MAX_ATTEMPTS {
        let Err((e, open)) = session.signout().await else {
            return;
        };
        if attempt == SIGN_OUT_MAX_ATTEMPTS || !is_retryable(&e) {
            log::warn!(
                "{}",
                describe("Failed to sign out after ending Pubky grants", &e)
            );
            return;
        }
        session = open;
        tokio::time::sleep(SIGN_OUT_RETRY_DELAY).await;
    }
}

async fn revoke_named_grants(manager: &GrantManager, path: &str) -> Result<u32, PubkyError> {
    let grants = manager
        .list()
        .await
        .map_err(|e| retryable_or_identity("list Pubky grants", e))?;
    let mut ended = 0;
    let mut failure = None;
    for grant in grants {
        if !names_path(&grant.capabilities, path) {
            continue;
        }
        match manager.revoke(&grant.grant_id).await {
            Ok(()) => ended += 1,
            Err(e) => {
                failure.get_or_insert_with(|| retryable_or_identity("end Pubky grant", e));
            }
        }
    }
    match failure {
        Some(failure) => Err(failure),
        None => Ok(ended),
    }
}

/// Whether one of a grant's capabilities has exactly this path. Compares the
/// listed text, so a grant with an action this version doesn't know counts too.
pub(super) fn names_path(capabilities: &str, path: &str) -> bool {
    capabilities
        .split(',')
        .any(|capability| capability.rsplit_once(':').is_some_and(|(p, _)| p == path))
}
