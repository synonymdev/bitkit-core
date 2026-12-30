//! Homeserver write locks for compare-and-set writes (from Paykit v0.1
//! `paykit-lib/src/pubky_routing/locks.rs`, without lease renewal: the
//! operations here are one bounded read and one write, far inside the lease).

use std::future::Future;
use std::time::Duration;

use pubky::{PubkySession, StatusCode, StorageLock};

use super::errors::{describe, server_status, PubkyError};

const WRITE_LOCK_TIMEOUT: Duration = Duration::from_secs(60);
/// Operations stop well before the lease ends, so a write never lands unlocked.
const OPERATION_LIMIT: Duration = Duration::from_secs(45);
const LOCK_ACQUISITION_MAX_ATTEMPTS: u64 = 8;

/// Run `operation` under an exclusive homeserver lock on `path`.
///
/// Contended acquisition is retried with bounded backoff. The lock is released
/// afterwards; a failed release leaves a bounded lease. An operation that runs
/// past its limit stops with an uncertain outcome: a write may have landed.
pub(super) async fn with_write_lock<T, F, Fut>(
    session: &PubkySession,
    path: &str,
    operation: F,
) -> Result<T, PubkyError>
where
    F: FnOnce(StorageLock) -> Fut,
    Fut: Future<Output = Result<T, PubkyError>>,
{
    let (result, _unreleased) = run_locked(session, path, operation).await?;
    result
}

/// [`with_write_lock`] for a caller that locks `path` again when `operation`
/// returns `None`. The lock has to be gone for that, so a failed release is then
/// sent once more, and is [`PubkyError::Transport`] when the lock may still be
/// held.
pub(super) async fn with_write_lock_to_retake<T, F, Fut>(
    session: &PubkySession,
    path: &str,
    operation: F,
) -> Result<Option<T>, PubkyError>
where
    F: FnOnce(StorageLock) -> Fut,
    Fut: Future<Output = Result<Option<T>, PubkyError>>,
{
    let (result, unreleased) = run_locked(session, path, operation).await?;
    if let (Ok(None), Some(lock)) = (&result, unreleased) {
        match session.storage().unlock(&lock).await {
            Ok(()) => {}
            // The lock is gone: the first release did arrive.
            Err(e) if server_status(&e) == Some(StatusCode::CONFLICT.as_u16()) => {}
            Err(e) => {
                return Err(PubkyError::transport(describe(
                    "Failed to release Pubky write lock",
                    &e,
                )))
            }
        }
    }
    result
}

/// What `operation` returned, and the lock if its release failed.
async fn run_locked<T, F, Fut>(
    session: &PubkySession,
    path: &str,
    operation: F,
) -> Result<(Result<T, PubkyError>, Option<StorageLock>), PubkyError>
where
    F: FnOnce(StorageLock) -> Fut,
    Fut: Future<Output = Result<T, PubkyError>>,
{
    let storage = session.storage();
    let mut attempt = 1;
    let lock = loop {
        match storage.lock(path, WRITE_LOCK_TIMEOUT).await {
            Ok(lock) => break lock,
            Err(e)
                if server_status(&e) == Some(StatusCode::LOCKED.as_u16())
                    && attempt < LOCK_ACQUISITION_MAX_ATTEMPTS =>
            {
                tokio::time::sleep(Duration::from_millis(50 * attempt)).await;
                attempt += 1;
            }
            Err(e) => return Err(lock_error("acquire Pubky write lock", e)),
        }
    };
    let result = match tokio::time::timeout(OPERATION_LIMIT, operation(lock.clone())).await {
        Ok(result) => result,
        Err(_) => Err(PubkyError::transport(
            "Pubky write lock operation timed out; its outcome is uncertain",
        )),
    };
    let released = storage.unlock(&lock).await;
    if let Err(e) = &released {
        log::warn!(
            "{}",
            describe("Failed to release Pubky write lock; waiting for expiry", e)
        );
    }
    Ok((result, released.is_err().then_some(lock)))
}

/// A refused lock or locked write: the resource or its lock moved on (409,
/// 412, 423), or the session lacks the capability (401, 403).
pub(super) fn lock_error(context: &str, err: pubky::Error) -> PubkyError {
    match server_status(&err) {
        Some(409 | 412 | 423) => {
            PubkyError::concurrent(format!("{}; reload it and retry", describe(context, &err)))
        }
        Some(401 | 403) => PubkyError::identity(format!(
            "{}; the Pubky session lacks the Pubky app profile capabilities",
            describe(context, &err)
        )),
        _ => PubkyError::transport(describe(context, &err)),
    }
}

/// A session without the Pubky app profile scopes: sign in again with them.
pub(super) fn missing_scope() -> PubkyError {
    PubkyError::identity("Pubky session lacks the Pubky app profile capabilities")
}
