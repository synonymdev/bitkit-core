//! Read only the retained 3.2 state, without opening a messaging runtime,
//! changing the registry, refreshing a grant or publishing any records.
#[cfg(test)]
mod encrypted_tests;
mod registry;

use chacha20poly1305::{
    aead::{Aead, Payload},
    KeyInit, XChaCha20Poly1305, XNonce,
};
use once_cell::sync::Lazy;
use serde::Deserialize;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;
use zeroize::Zeroizing;

use registry::Generation;

use super::{
    archive, parse_public_key, IdentityMismatch, InvalidBackup, LegacyPaykitBackup,
    LegacyPaykitBackupError, UnsupportedVersion, MAX_BACKUP_BYTES,
};
use crate::ffi_guard::lock_or_recover;
use crate::modules::pubky::{
    fetch_public_resource, list_pubky_directory_page, public_resource, public_resource_age,
    PubkyError,
};

const WRITES: &str = "/pub/paykit/v0/shared-state-writes/";
const REGISTRY: &str = "/pub/paykit/v0/app-registry.json";
const SHARED_STATE: &str = "/pub/paykit/v0/shared-state.bin";

/// As many markers as 3.2 itself looks at before it writes.
const MAX_MARKERS: u16 = 100;

/// No 3.2 write lasts this long after its marker was stored. The upload follows
/// at once and gives up after 30 s, the homeserver takes it only under a lock
/// that ends 60 s after its last renewal, and each storage call there ends
/// after 60 s.
const WRITE_LIMIT: Duration = Duration::from_secs(10 * 60);

/// When this process first saw each marker.
type Seen = Mutex<HashMap<String, Instant>>;
static SEEN: Lazy<Seen> = Lazy::new(Seen::default);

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
        let (registry, current) = stable_read(
            || {
                let directory = writes.clone();
                async move {
                    let markers = list_pubky_directory_page(directory, None, MAX_MARKERS).await?;
                    is_write_pending(markers, &SEEN, |marker| async move {
                        public_resource_age(&marker).await
                    })
                    .await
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

/// Whether a 3.2 write can still change the state. An app stopped in the middle
/// of one leaves its marker, which only the next run of 3.2 clears, and after an
/// update there is none. The state is replaced as a whole, so once no write can
/// arrive any more it can be read. A marker is old if the homeserver says so, or
/// if this process saw it long enough ago, for one that gives no `age`.
async fn is_write_pending<F>(
    markers: Vec<String>,
    seen: &Seen,
    age: impl Fn(String) -> F,
) -> Result<bool, PubkyError>
where
    F: Future<Output = Result<Option<Duration>, PubkyError>>,
{
    let new: Vec<_> = {
        let mut seen = lock_or_recover(seen, "3.2 write markers");
        let now = Instant::now();
        markers
            .into_iter()
            .filter(|marker| now - *seen.entry(marker.clone()).or_insert(now) < WRITE_LIMIT)
            .collect()
    };
    for marker in new {
        if age(marker).await?.is_none_or(|age| age < WRITE_LIMIT) {
            return Ok(true);
        }
    }
    Ok(false)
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

    /// Asks about markers of the given ages, `None` for one the homeserver gives no age for.
    async fn pending(seen: &Seen, ages: &[Option<Duration>]) -> bool {
        let markers = (0..ages.len()).map(|i| i.to_string()).collect();
        let age = |marker: String| std::future::ready(Ok(ages[marker.parse::<usize>().unwrap()]));
        is_write_pending(markers, seen, age).await.unwrap()
    }

    #[tokio::test]
    async fn test_shared_state_ignores_only_markers_older_than_any_write() {
        let old = Some(WRITE_LIMIT);
        let recent = Some(WRITE_LIMIT - Duration::from_secs(1));
        for (ages, expected) in [
            (vec![], false),
            (vec![old], false),
            (vec![old, old], false),
            (vec![recent], true),
            (vec![Some(Duration::ZERO)], true),
            (vec![old, recent], true),
            (vec![recent, old], true),
            (vec![None], true),
            (vec![old, None], true),
        ] {
            assert_eq!(pending(&Seen::default(), &ages).await, expected, "{ages:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_shared_state_marker_without_an_age_blocks_only_for_a_while() {
        let seen = Seen::default();
        assert!(pending(&seen, &[None, None]).await);
        tokio::time::advance(WRITE_LIMIT - Duration::from_secs(1)).await;
        assert!(pending(&seen, &[None, None]).await);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!pending(&seen, &[None, None]).await);
        // One that came later has its own wait.
        assert!(pending(&seen, &[None, None, None]).await);
    }

    #[tokio::test]
    async fn test_shared_state_marker_that_cannot_be_checked_fails_the_read() {
        let result = is_write_pending(vec!["marker".into()], &Seen::default(), |_| {
            std::future::ready(Err(PubkyError::transport("offline")))
        })
        .await;
        assert!(matches!(result, Err(PubkyError::Transport { .. })));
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
