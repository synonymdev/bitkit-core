//! Read only the retained 3.2 state, without opening a messaging runtime,
//! changing the registry, refreshing a grant or publishing any records.
#[cfg(test)]
mod encrypted_tests;
mod registry;

use chacha20poly1305::{
    aead::{Aead, Payload},
    KeyInit, XChaCha20Poly1305, XNonce,
};
use serde::Deserialize;
use std::future::Future;
use std::time::Duration;
use tokio::time::{sleep_until, Instant};
use zeroize::Zeroizing;

use registry::Generation;

use super::{
    archive, parse_public_key, IdentityMismatch, InvalidBackup, LegacyPaykitBackup,
    LegacyPaykitBackupError, UnsupportedVersion, MAX_BACKUP_BYTES,
};
use crate::modules::pubky::{
    fetch_public_resource, list_pubky_directory_page, public_resource, PubkyError,
};

const WRITES: &str = "/pub/paykit/v0/shared-state-writes/";
const REGISTRY: &str = "/pub/paykit/v0/app-registry.json";
const SHARED_STATE: &str = "/pub/paykit/v0/shared-state.bin";

/// How long a read waits for a 3.2 write to end before it goes ahead.
const WRITE_WAIT: Duration = Duration::from_secs(10);
const WRITE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Deserialize)]
struct Envelope<'a> {
    version: u32,
    key_generation: u64,
    nonce: [u8; 24],
    #[serde(borrow)]
    ciphertext: &'a [u8],
}

/// Fetch the current encrypted 3.2 state for a locally owned identity.
/// Pass the highest generation saved by Bitkit 3.2, or 1 if absent. Never
/// use this call to assume ownership of an identity managed elsewhere.
/// A missing file is not evidence that an existing user has no blocks.
#[uniffi::export]
pub async fn fetch_legacy_paykit_state(
    expected_public_key: String,
    secret_key_hex: String,
    minimum_generation: u64,
) -> Result<Option<LegacyPaykitBackup>, LegacyPaykitBackupError> {
    let (owner, root) = checked_root(&expected_public_key, Zeroizing::new(secret_key_hex))?;
    if minimum_generation == 0 {
        return Err(IdentityMismatch);
    }
    crate::read_pubky(async move {
        let owner = owner.as_str();
        let writes = public_resource(owner, WRITES)?;
        let (registry, current) = settled_read(
            || {
                let directory = writes.clone();
                async move {
                    Ok(!list_pubky_directory_page(directory, None, 1)
                        .await?
                        .is_empty())
                }
            },
            |path, limit| async move {
                fetch_public_resource(&public_resource(owner, path)?, limit).await
            },
        )
        .await?;
        Ok(snapshot(
            &root,
            owner,
            minimum_generation,
            registry.as_deref(),
            current.as_deref(),
        ))
    })
    .await
    .map_err(|_| LegacyPaykitBackupError::StateUnavailable)?
}

/// Reads once no 3.2 write is going on, or after [`WRITE_WAIT`] all the same.
/// An app stopped in the middle of a write leaves its marker for good, because
/// only the next run of 3.2 clears it. The state is replaced as a whole, so the
/// one read then is the one from before that write.
async fn settled_read<P, F>(
    mut pending: impl FnMut() -> P,
    mut fetch: impl FnMut(&'static str, usize) -> F,
) -> Result<(Option<Vec<u8>>, Option<Vec<u8>>), PubkyError>
where
    P: Future<Output = Result<bool, PubkyError>>,
    F: Future<Output = Result<Option<Vec<u8>>, PubkyError>>,
{
    let deadline = Instant::now() + WRITE_WAIT;
    loop {
        let waits = Instant::now() < deadline;
        let writes = || {
            let pending = waits.then(&mut pending);
            async move {
                match pending {
                    Some(pending) => pending.await,
                    None => Ok(false),
                }
            }
        };
        match stable_read(writes, &mut fetch).await {
            Err(PubkyError::ConcurrentUpdate { .. }) if waits => {
                sleep_until(deadline.min(Instant::now() + WRITE_CHECK_INTERVAL)).await;
            }
            result => return result,
        }
    }
}

// An interrupted 3.2 writer can finish during the download. Check both
// markers and revisions. We have no authority to clear or replay writes.
async fn stable_read<P, F>(
    mut pending: impl FnMut() -> P,
    mut fetch: impl FnMut(&'static str, usize) -> F,
) -> Result<(Option<Vec<u8>>, Option<Vec<u8>>), PubkyError>
where
    P: Future<Output = Result<bool, PubkyError>>,
    F: Future<Output = Result<Option<Vec<u8>>, PubkyError>>,
{
    let busy = || PubkyError::concurrent("3.2 state is changing");
    if pending().await? {
        return Err(busy());
    }
    // Release the first body before downloading a second copy.
    let first = fetch(SHARED_STATE, MAX_BACKUP_BYTES)
        .await?
        .map(|data| blake3::hash(&data));
    let registry = fetch(REGISTRY, 64 * 1024).await?;
    let current = fetch(SHARED_STATE, MAX_BACKUP_BYTES).await?;
    if pending().await? || current.as_deref().map(blake3::hash) != first {
        return Err(busy());
    }
    Ok((registry, current))
}

fn checked_root(
    expected: &str,
    secret: Zeroizing<String>,
) -> Result<(String, Zeroizing<[u8; 32]>), LegacyPaykitBackupError> {
    let owner = parse_public_key(expected).map_err(|_| IdentityMismatch)?;
    let mut root = Zeroizing::new([0u8; 32]);
    hex::decode_to_slice(secret.as_bytes(), root.as_mut()).map_err(|_| IdentityMismatch)?;
    if pubky::Keypair::from_secret(&root).public_key() != owner {
        return Err(IdentityMismatch);
    }
    Ok((owner.z32(), root))
}

fn snapshot(
    root: &[u8; 32],
    owner: &str,
    minimum_generation: u64,
    registry: Option<&[u8]>,
    bytes: Option<&[u8]>,
) -> Result<Option<LegacyPaykitBackup>, LegacyPaykitBackupError> {
    let generation = Generation::read(registry, minimum_generation)?;
    match bytes {
        Some(data) => open(root, owner, generation, data).map(Some),
        None if generation.noise.is_some() => Err(LegacyPaykitBackupError::StateUnavailable),
        None => Ok(None),
    }
}

fn open(
    root: &[u8; 32],
    owner: &str,
    registry: Generation,
    bytes: &[u8],
) -> Result<LegacyPaykitBackup, LegacyPaykitBackupError> {
    if bytes.len() > MAX_BACKUP_BYTES {
        return Err(InvalidBackup);
    }
    let (env, trailing) =
        postcard::take_from_bytes::<Envelope>(bytes).map_err(|_| InvalidBackup)?;
    if !trailing.is_empty() {
        return Err(InvalidBackup);
    }
    if env.version != 1 {
        return Err(UnsupportedVersion);
    }
    let generation = registry.number;
    if generation != env.key_generation {
        return Err(IdentityMismatch);
    }
    let mut input = Zeroizing::new([0u8; 40]);
    input[..32].copy_from_slice(root);
    input[32..].copy_from_slice(&generation.to_be_bytes());
    let secret = Zeroizing::new(blake3::derive_key("paykit/identity-secret", &*input));
    let noise = Zeroizing::new(blake3::derive_key("paykit/noise", &*secret));
    let noise_key = pubky::Keypair::from_secret(&noise).public_key().z32();
    if registry.noise.is_some_and(|key| key != noise_key) {
        return Err(IdentityMismatch);
    }
    let key = Zeroizing::new(blake3::derive_key("paykit/shared-state", &*secret));
    let cipher = XChaCha20Poly1305::new((&*key).into());
    let aad = format!("{owner}:{generation}");
    let decrypted = Zeroizing::new(
        cipher
            .decrypt(
                XNonce::from_slice(&env.nonce),
                Payload {
                    msg: env.ciphertext,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| InvalidBackup)?,
    );
    archive::shared::read(&decrypted, owner, &noise_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_shared_state_refuses_interrupted_or_changing_writes() {
        for (markers, first, last, stable) in [
            ([false, false], Some(1), Some(1), true),
            ([false, false], None, None, true),
            ([true, false], Some(1), Some(1), false),
            ([false, true], Some(1), Some(1), false),
            ([false, false], Some(1), Some(2), false),
            ([false, false], None, Some(1), false),
            ([false, false], Some(1), None, false),
        ] {
            let mut writes = markers.into_iter();
            let mut replies = [
                (SHARED_STATE, MAX_BACKUP_BYTES, first),
                (REGISTRY, 64 * 1024, Some(3)),
                (SHARED_STATE, MAX_BACKUP_BYTES, last),
            ]
            .into_iter();
            let result = stable_read(
                || std::future::ready(Ok(writes.next().unwrap())),
                |path, limit| {
                    let (expected, bound, reply) = replies.next().unwrap();
                    assert_eq!((path, limit), (expected, bound));
                    std::future::ready(Ok(reply.map(|v| vec![v])))
                },
            )
            .await;
            if stable {
                assert_eq!(result.unwrap(), (Some(vec![3]), last.map(|v| vec![v])));
            } else {
                assert!(matches!(result, Err(PubkyError::ConcurrentUpdate { .. })));
            }
            assert_eq!(replies.len(), if markers[0] { 3 } else { 0 });
            assert_eq!(writes.len(), usize::from(markers[0]));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_shared_state_waits_only_a_short_time_for_a_write() {
        let seconds = Duration::from_secs;
        for (write_ends_after, waited) in [
            (Some(seconds(0)), seconds(0)),
            (Some(seconds(3)), seconds(3)),
            (None, WRITE_WAIT),
        ] {
            let started = Instant::now();
            let result = settled_read(
                || {
                    let is_over = write_ends_after.is_some_and(|end| started.elapsed() >= end);
                    std::future::ready(Ok(!is_over))
                },
                |path, _| std::future::ready(Ok(Some(path.as_bytes().to_vec()))),
            )
            .await;
            let expected = [REGISTRY, SHARED_STATE].map(|path| Some(path.as_bytes().to_vec()));
            assert_eq!(result.unwrap(), expected.into());
            assert_eq!(started.elapsed(), waited);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_shared_state_that_changes_during_a_read_is_read_again() {
        let mut states = [1, 2, 2, 2].into_iter();
        let result = settled_read(
            || std::future::ready(Ok(false)),
            |path, _| {
                let byte = if path == REGISTRY {
                    3
                } else {
                    states.next().unwrap()
                };
                std::future::ready(Ok(Some(vec![byte])))
            },
        )
        .await;
        assert_eq!(result.unwrap(), (Some(vec![3]), Some(vec![2])));
        assert_eq!(states.len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn test_shared_state_read_that_fails_is_not_repeated() {
        let started = Instant::now();
        let result = settled_read(
            || std::future::ready(Err(PubkyError::transport("offline"))),
            |_, _| std::future::ready(Ok(None)),
        )
        .await;
        assert!(matches!(result, Err(PubkyError::Transport { .. })));
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[test]
    fn test_shared_state_checks_ownership_before_read() {
        let owner = pubky::Keypair::from_secret(&[1; 32]).public_key().z32();
        let own = || Zeroizing::new("01".repeat(32));
        assert!(checked_root(&format!("pubky{owner}"), own()).is_ok());
        assert!(matches!(
            checked_root(&owner, Zeroizing::new("02".repeat(32))),
            Err(IdentityMismatch)
        ));
        assert!(matches!(
            checked_root("invalid", own()),
            Err(IdentityMismatch)
        ));
    }

    #[test]
    fn test_shared_state_refuses_missing_or_unsupported_data() {
        let read = |bytes: &[u8]| snapshot(&[1; 32], "", 1, None, Some(bytes));
        assert!(matches!(read(&[]), Err(InvalidBackup)));
        let registry = br#"{"version":1,"kind":"paykit.app_registry","key_generation":1,"apps":{},"default_apps_by_endpoint":{},"noise_public_key":"missing"}"#;
        assert!(matches!(
            snapshot(&[1; 32], "", 1, Some(registry), None),
            Err(LegacyPaykitBackupError::StateUnavailable)
        ));
        assert!(matches!(snapshot(&[1; 32], "", 1, None, None), Ok(None)));
        let mut bad = [0; 27];
        bad[0] = 2;
        assert!(matches!(read(&bad), Err(UnsupportedVersion)));
        bad[0] = 1;
        bad[1] = 2;
        assert!(matches!(read(&bad), Err(IdentityMismatch)));
        bad[1] = 1;
        assert!(matches!(read(&bad), Err(InvalidBackup)));
    }
}
