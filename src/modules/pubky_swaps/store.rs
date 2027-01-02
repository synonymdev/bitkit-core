//! One JSON file per swap under `<base>/pubky_swaps/`.
//!
//! A record holds the swap's key index, not its keys, which come from the seed and the index. Its
//! saved claim does carry the preimage, before the claim is broadcast too. The contract is synced
//! to disk before the invoice is handed to the app.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock};

use serde::{Deserialize, Serialize};
use swap_common::messages::{Quote, SwapAccept};
use swap_common::paykit_cap::ContractReply;

use super::errors::PubkySwapError;
use crate::ffi_guard::lock_or_recover;

/// The current base path; `init_db` may move it, like every other store it opens.
///
/// Read and written through a poisoned lock too: the path is replaced in one assignment, so a
/// panic elsewhere cannot leave it half-written.
static BASE: RwLock<Option<PathBuf>> = RwLock::new(None);
/// One write or wipe at a time. `write_atomic` leaves either the old file or the new one, so a panic
/// under it leaves nothing to repair and the next writer takes the lock over.
static LOCK: Mutex<()> = Mutex::new(());
/// The wipes since the app started, each counted under `LOCK` once it has deleted the files.
static WIPES: AtomicU64 = AtomicU64::new(0);
const LOCK_NAME: &str = "pubky swaps store";

/// The wipes before an operation started. An exported call takes it before it hands its work to the
/// runtime, where a wipe may come first, and every write needs it: after a wipe the store refuses
/// what the operation still has of the old wallet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WipeCount(u64);

/// Doesn't wait for a wipe that is running: an operation that starts meanwhile is of the old wallet
/// too, so that wipe has to count against it.
pub(crate) fn wipe_count() -> WipeCount {
    WipeCount(WIPES.load(Ordering::SeqCst))
}

impl WipeCount {
    /// Fails when a wipe ran since.
    pub(super) fn check(self) -> Result<(), PubkySwapError> {
        self.lock().map(drop)
    }

    /// The write lock, for a write of the wallet the operation started with.
    fn lock(self) -> Result<MutexGuard<'static, ()>, PubkySwapError> {
        let guard = lock_or_recover(&LOCK, LOCK_NAME);
        if wipe_count() == self {
            Ok(guard)
        } else {
            Err(PubkySwapError::storage("the wallet was wiped"))
        }
    }

    /// `saved`, but a write that failed after a wipe counts as done. For the writes around a
    /// claim's broadcast: there is no record left to keep, and the contact's payment must still
    /// go out.
    pub(super) fn or_wiped(self, saved: Result<(), PubkySwapError>) -> Result<(), PubkySwapError> {
        if saved.is_err() && self.check().is_err() {
            log::info!("pubky swaps: the wallet was wiped, going on with the claim unsaved");
            return Ok(());
        }
        saved
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SwapRecord {
    pub swap_id: String,
    /// Hex of the random index the swap's claim key and preimage derive from (see `keys`).
    pub key_index: String,
    pub provider_pubky: String,
    pub network: bitcoin::Network,
    pub electrum_url: String,
    /// The quote this wallet committed to; absent for a swap rebuilt from a provider's listing.
    #[serde(default)]
    pub quote: Option<Quote>,
    /// Lockup confirmations the provider requires before the claim.
    pub required_confirmations: u32,
    pub accept: SwapAccept,
    pub destination_address: String,
    pub delivered_sat: u64,
    pub claim_fee_sat: u64,
    pub claim_txid: Option<String>,
    /// The signed claim, kept so it can be broadcast again while it is unconfirmed.
    #[serde(default)]
    pub claim_tx_hex: Option<String>,
    /// Whether a broadcast of the claim was ever attempted, so its preimage may be public.
    #[serde(default)]
    pub claim_published: bool,
    /// Whether the server accepted the claim or it showed up in the chain's history.
    #[serde(default)]
    pub claim_seen: bool,
    /// A restored swap whose provider listed a claim it saw, which the chain has not shown, and
    /// whose payment the wallet's node shows settled. Its preimage is public, so the wallet claims
    /// once the lockup has its confirmations, whatever the window.
    #[serde(default)]
    pub claim_listed: bool,
    /// The contract the provider signed over this wallet's commit; absent for a swap rebuilt
    /// from a provider's listing.
    #[serde(default)]
    pub contract: Option<ContractReply>,
    /// Whether the provider takes a wake capability for this swap: it advertised `swap-wake-v1`
    /// and the swap was quoted with the claimable hint. False for a swap rebuilt from a listing.
    #[serde(default)]
    pub takes_wake: bool,
    pub created_at_unix: u64,
}

pub(crate) fn init(base_path: &str) -> Result<(), PubkySwapError> {
    let dir = Path::new(base_path).join("pubky_swaps");
    fs::create_dir_all(&dir)?;
    *BASE
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(dir);
    Ok(())
}

pub(super) fn dir() -> Result<PathBuf, PubkySwapError> {
    BASE.read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .ok_or_else(|| PubkySwapError::storage("Database not initialized. Call init_db first."))
}

/// Writes a file of the store, whose folder is created if needed.
pub(super) fn write(path: &Path, bytes: &[u8], started: WipeCount) -> Result<(), PubkySwapError> {
    let _guard = started.lock()?;
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    write_atomic(path, bytes)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), PubkySwapError> {
    let tmp = path.with_extension("tmp");
    let mut file = fs::File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(tmp, path)?;
    if let Some(parent) = path.parent() {
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

pub(crate) fn save(record: &SwapRecord, started: WipeCount) -> Result<(), PubkySwapError> {
    let _guard = started.lock()?;
    let path = dir()?.join(format!("{}.json", record.swap_id));
    write_atomic(&path, &serde_json::to_vec_pretty(record)?)
}

/// Saves a new swap, refusing an id already on file: the provider names the id, so an acceptance
/// that reused an earlier swap's would otherwise replace its contract, key index and saved claim.
pub(crate) fn create(record: &SwapRecord, started: WipeCount) -> Result<(), PubkySwapError> {
    let _guard = started.lock()?;
    let path = dir()?.join(format!("{}.json", record.swap_id));
    if path.try_exists()? {
        return Err(PubkySwapError::storage(format!(
            "swap {} is already on file",
            record.swap_id
        )));
    }
    write_atomic(&path, &serde_json::to_vec_pretty(record)?)
}

/// Fails unless the swap an operation saved is still on file.
pub(crate) fn check_kept(swap_id: &str, started: WipeCount) -> Result<(), PubkySwapError> {
    read_kept(&dir()?.join(format!("{swap_id}.json")), started).map(drop)
}

/// The file an operation wrote. Fails unless it is still there.
pub(super) fn read_kept(path: &Path, started: WipeCount) -> Result<Vec<u8>, PubkySwapError> {
    let _guard = started.lock()?;
    fs::read(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => PubkySwapError::storage("the swap's file was deleted"),
        _ => e.into(),
    })
}

/// Deletes every swap record and saved claim, with the claims kept in `dispatch/`. The directory
/// stays, since the apps wipe without opening the databases again. Links are deleted, not followed.
/// What an operation started before this still writes is refused, unless the wipe fails: what it
/// left on file is then written as before.
pub(super) fn wipe() -> Result<(), PubkySwapError> {
    let _guard = lock_or_recover(&LOCK, LOCK_NAME);
    let dir = dir()?;
    match fs::remove_dir_all(&dir) {
        // A wipe that stopped before it put the directory back can be run again.
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {
            WIPES.fetch_add(1, Ordering::SeqCst);
        }
    }
    fs::create_dir_all(&dir)?;
    Ok(())
}

/// Every record on file. A file that cannot be read is skipped with a warning.
pub(crate) fn list() -> Result<Vec<SwapRecord>, PubkySwapError> {
    let mut records = vec![];
    for entry in fs::read_dir(dir()?)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            match fs::read(&path)
                .map_err(PubkySwapError::from)
                .and_then(|bytes| Ok(serde_json::from_slice(&bytes)?))
            {
                Ok(record) => records.push(record),
                Err(e) => log::warn!("pubky swaps: skipping {}: {e}", path.display()),
            }
        }
    }
    Ok(records)
}

pub(crate) fn load(swap_id: &str) -> Result<SwapRecord, PubkySwapError> {
    let path = dir()?.join(format!("{swap_id}.json"));
    match fs::read(&path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(PubkySwapError::NotFound {
            error_details: swap_id.to_string(),
        }),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A panic while a store lock was held used to poison it, and every later save, load or
    /// `init_db` panicked on `unwrap()`.
    #[test]
    #[serial_test::serial(pubky_swaps_store)]
    fn store_locks_recover_after_a_panic() {
        let base = std::env::temp_dir().join(format!("pubky-swaps-{}", uuid::Uuid::new_v4()));
        init(base.to_str().unwrap()).unwrap();
        let _ = std::thread::spawn(|| {
            let _base = BASE.write().unwrap();
            let _writing = LOCK.lock().unwrap();
            panic!("poison the store locks");
        })
        .join();
        assert!(BASE.is_poisoned() && LOCK.is_poisoned());

        // The path set before the panic is still the one in use.
        assert_eq!(dir().unwrap(), base.join("pubky_swaps"));
        assert!(matches!(
            load("missing"),
            Err(PubkySwapError::NotFound { .. })
        ));
        let path = dir().unwrap().join("probe.json");
        write_atomic(&path, b"{}").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{}");
        // No record parses from the probe file, and listing skips it instead of failing.
        assert!(list().unwrap().is_empty());

        // `init_db` can still move the store.
        let moved = std::env::temp_dir().join(format!("pubky-swaps-{}", uuid::Uuid::new_v4()));
        init(moved.to_str().unwrap()).unwrap();
        assert_eq!(dir().unwrap(), moved.join("pubky_swaps"));
        BASE.clear_poison();
        LOCK.clear_poison();
    }

    /// A call that came while a wipe deleted the files used to wait for it and count as the next
    /// wallet's, so it could write the old wallet's swap back.
    #[test]
    #[serial_test::serial(pubky_swaps_store)]
    fn a_call_during_a_wipe_is_of_the_old_wallet() {
        let base = tempfile::tempdir().unwrap();
        init(base.path().to_str().unwrap()).unwrap();
        let (arrived, arrival) = std::sync::mpsc::channel();

        // Held as by a wipe that deletes the files.
        let wiping = lock_or_recover(&LOCK, LOCK_NAME);
        std::thread::spawn(move || arrived.send(wipe_count()));
        let started = arrival.recv_timeout(std::time::Duration::from_secs(20));
        drop(wiping);
        wipe().unwrap();

        let started = started.expect("the call waits for the wipe");
        assert!(write(&dir().unwrap().join("old.json"), b"{}", started).is_err());
        assert_eq!(fs::read_dir(dir().unwrap()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(pubky_swaps_store)]
    fn a_wipe_deletes_links_and_keeps_what_they_point_to() {
        use std::os::unix::fs::symlink;

        let base = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let kept = outside.path().join("kept.json");
        fs::write(&kept, b"{}").unwrap();
        init(base.path().to_str().unwrap()).unwrap();
        let swaps = dir().unwrap();

        symlink(outside.path(), swaps.join("dispatch")).unwrap();
        wipe().unwrap();
        assert!(kept.exists());
        assert_eq!(fs::read_dir(&swaps).unwrap().count(), 0);

        // The store's own directory as a link.
        fs::remove_dir(&swaps).unwrap();
        symlink(outside.path(), &swaps).unwrap();
        wipe().unwrap();
        assert!(kept.exists());
        assert!(fs::symlink_metadata(&swaps).unwrap().is_dir());
    }
}

/// Poisons the store's write lock the way a panic in a writer would.
#[cfg(test)]
pub(crate) fn poison_write_lock() {
    let _ = std::thread::spawn(|| {
        let _writing = LOCK.lock().unwrap();
        panic!("poison the store write lock");
    })
    .join();
    assert!(LOCK.is_poisoned());
}
