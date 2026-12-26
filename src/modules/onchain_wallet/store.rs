//! The wallet's SQLite file: one row of metadata, the loaded accounts, each account's BDK
//! change sets, appended as JSON and merged on load, the transactions the wallet
//! broadcast that are not confirmed yet, and the events the app has not acknowledged.
//!
//! Change sets and broadcasts hold public data only (public descriptors, signed
//! transactions, indexes). Nothing here ever receives a mnemonic, seed or private key.
//!
//! Every write is one short transaction on the calling thread. No caller holds one across
//! network work.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bdk_chain::Merge;
use bdk_wallet::ChangeSet;
use bitcoin::{Transaction, Txid};
use once_cell::sync::Lazy;
use rusqlite::{params, Connection, ErrorCode, OptionalExtension, TransactionBehavior};

use super::errors::OnchainWalletError;
use super::types::{
    OnchainAddressType, OnchainBroadcastKind, OnchainBroadcastState, OnchainWalletAccount,
    OnchainWalletEvent,
};
use crate::ffi_guard::lock_or_recover;

pub(super) const STORE_FILE_NAME: &str = "onchain_wallet.sqlite";

/// Version of the schema below, kept in `PRAGMA user_version`. A later version adds a
/// migration step in [`Store::migrate`]; a store with a higher version is refused.
///
/// Versions 1 to 3 were schemas of builds from before the first release. No release
/// wrote them and nothing migrates them: such a store is refused as corrupt, and the app
/// deletes it and scans again.
pub(super) const SCHEMA_VERSION: u32 = 4;

/// Rows of one account above which a load rewrites them as one.
const COMPACT_ROWS_ON_LOAD: usize = 32;

const SCHEMA: &str = "
    CREATE TABLE wallet_meta (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        network TEXT NOT NULL,
        seed_id TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );
    CREATE TABLE accounts (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        address_type TEXT NOT NULL,
        account_index INTEGER NOT NULL,
        last_full_scan_at INTEGER,
        last_sync_at INTEGER,
        UNIQUE (address_type, account_index)
    );
    CREATE TABLE changesets (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
        data TEXT NOT NULL
    );
    CREATE INDEX changesets_account ON changesets(account_id, id);
    CREATE TABLE broadcasts (
        txid TEXT PRIMARY KEY,
        raw_tx BLOB NOT NULL,
        state TEXT NOT NULL,
        kind TEXT NOT NULL,
        replaces_txid TEXT,
        fee_sats INTEGER NOT NULL,
        created_at INTEGER NOT NULL,
        last_attempt_at INTEGER NOT NULL,
        attempts INTEGER NOT NULL,
        payments TEXT NOT NULL,
        missed_at INTEGER
    );
    CREATE TABLE events (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        data TEXT NOT NULL
    );
";

/// Stores opened in this process. Two wallets on one store would hand out the same addresses
/// and overwrite each other's indexes.
static OPEN_STORES: Lazy<Mutex<HashSet<PathBuf>>> = Lazy::new(|| Mutex::new(HashSet::new()));

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn sql_error(error: rusqlite::Error) -> OnchainWalletError {
    match &error {
        rusqlite::Error::SqliteFailure(failure, _)
            if matches!(
                failure.code,
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase
            ) =>
        {
            OnchainWalletError::corrupt(error)
        }
        // A column that holds another type than the schema's is data this code did not write.
        rusqlite::Error::InvalidColumnType(..)
        | rusqlite::Error::IntegralValueOutOfRange(..)
        | rusqlite::Error::FromSqlConversionFailure(..) => OnchainWalletError::corrupt(error),
        _ => OnchainWalletError::persistence(error),
    }
}

fn network_name(network: bitcoin::Network) -> &'static str {
    match network {
        bitcoin::Network::Bitcoin => "bitcoin",
        bitcoin::Network::Testnet => "testnet",
        bitcoin::Network::Testnet4 => "testnet4",
        bitcoin::Network::Signet => "signet",
        bitcoin::Network::Regtest => "regtest",
    }
}

/// A write that belongs with a change set and commits in its transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SideWrite {
    /// The account finished a sync at `at`.
    Synced { full_scan: bool, at: u64 },
}

/// What one account contributes to a [`Store::write_batch`]: its staged change set, when
/// it has one, and the writes that belong with it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct AccountWrite {
    pub account_id: i64,
    pub changeset: Option<ChangeSet>,
    pub side_writes: Vec<SideWrite>,
}

/// A transaction the wallet handed to a server, kept until it confirms or is given up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BroadcastRow {
    pub txid: Txid,
    /// The signed transaction, so the same one can be sent again.
    pub tx: Arc<Transaction>,
    pub state: OnchainBroadcastState,
    pub kind: OnchainBroadcastKind,
    pub replaces: Option<Txid>,
    pub fee_sats: u64,
    pub created_at: u64,
    pub last_attempt_at: u64,
    pub attempts: u32,
    /// When a sync first found the server without the transaction, until one finds it
    /// there, it is sent again or it is dropped. A later sync drops it only when this
    /// is long enough ago, which it can be in a later session of the app.
    pub missed_at: Option<u64>,
    /// The transaction is in a block. The row stays for a few more blocks, so that a
    /// reorg that unconfirms the transaction finds it tracked. Stored as its own state.
    pub confirmed: bool,
    /// A transaction in a block spends one of its coins, or a coin of a transaction it
    /// descends from. The row stays, unlisted, until that block is a few deep: a reorg
    /// can make the transaction valid again. Stored as its own state.
    pub conflicted: bool,
    /// The payments the transaction is a version of, each named by the txid of its first
    /// transaction. A send starts a payment of its own, a fee bump belongs to the payments
    /// of what it replaces, and a send that was made to spend a coin of an unsettled
    /// payment to the same address belongs to that payment. Never empty.
    pub payments: Vec<Txid>,
}

/// A broadcast the wallet stopped tracking whose transaction may still confirm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RetiredRow {
    /// The row as it was when it was retired.
    pub row: BroadcastRow,
    /// The app dismissed it, so it no longer stands in the way of a new payment to the
    /// address it pays. Its change address stays taken all the same.
    pub dismissed: bool,
}

/// A change to the stored broadcasts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BroadcastWrite {
    /// Inserts the row or replaces the one with its txid.
    Put(BroadcastRow),
    /// Stops tracking the row's transaction and keeps the transaction: it may still
    /// confirm, and until it cannot, the change address it pays is not given out again.
    Retire(Txid),
    /// As [`Self::Retire`], on the app's word that it gave the transaction up.
    Dismiss(Txid),
    Delete(Txid),
}

fn state_name(row: &BroadcastRow) -> &'static str {
    if row.confirmed {
        return "confirmed";
    }
    if row.conflicted {
        return "conflicted";
    }
    match row.state {
        OnchainBroadcastState::Unknown => "unknown",
        OnchainBroadcastState::Accepted => "accepted",
        OnchainBroadcastState::Dropped => "dropped",
    }
}

fn payments_text(payments: &[Txid]) -> String {
    let payments: Vec<String> = payments.iter().map(Txid::to_string).collect();
    payments.join(",")
}

fn kind_name(kind: OnchainBroadcastKind) -> &'static str {
    match kind {
        OnchainBroadcastKind::Send => "send",
        OnchainBroadcastKind::SendAll => "send_all",
        OnchainBroadcastKind::FeeBump => "rbf",
        OnchainBroadcastKind::Cpfp => "cpfp",
    }
}

fn stored_secs(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AccountRow {
    pub id: i64,
    pub last_full_scan_at: Option<u64>,
    pub last_sync_at: Option<u64>,
}

pub(super) struct Store {
    connection: Mutex<Connection>,
    registered_path: PathBuf,
    /// Makes every write fail, to test what a full disk does.
    #[cfg(test)]
    fail_writes: std::sync::atomic::AtomicBool,
    /// Makes a batch write fail after its statements ran, at the commit.
    #[cfg(test)]
    fail_commits: std::sync::atomic::AtomicBool,
}

impl Drop for Store {
    fn drop(&mut self) {
        lock_or_recover(&OPEN_STORES, "onchain wallet open stores").remove(&self.registered_path);
    }
}

/// Removes its path from [`OPEN_STORES`] unless the store took it over.
struct Registration {
    path: Option<PathBuf>,
}

impl Registration {
    fn claim(path: PathBuf) -> Result<Self, OnchainWalletError> {
        if !lock_or_recover(&OPEN_STORES, "onchain wallet open stores").insert(path.clone()) {
            return Err(OnchainWalletError::StoreInUse);
        }
        Ok(Self { path: Some(path) })
    }

    fn keep(mut self) -> Option<PathBuf> {
        self.path.take()
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            lock_or_recover(&OPEN_STORES, "onchain wallet open stores").remove(&path);
        }
    }
}

fn store_dir(storage_path: &str) -> Result<PathBuf, OnchainWalletError> {
    if storage_path.trim().is_empty() {
        return Err(OnchainWalletError::invalid_input("storage path is empty"));
    }
    Ok(PathBuf::from(storage_path))
}

/// The path a store is registered under: the directory as the file system names it.
fn registered_path(dir: &Path) -> Result<PathBuf, OnchainWalletError> {
    dir.canonicalize()
        .map(|dir| dir.join(STORE_FILE_NAME))
        .map_err(OnchainWalletError::persistence)
}

impl Store {
    /// Opens or creates the store in the directory `storage_path`, and checks that it belongs
    /// to `network` and `seed_id`.
    pub(super) fn open(
        storage_path: &str,
        network: bitcoin::Network,
        seed_id: &str,
    ) -> Result<Arc<Self>, OnchainWalletError> {
        let dir = store_dir(storage_path)?;
        std::fs::create_dir_all(&dir).map_err(OnchainWalletError::persistence)?;
        let registration = Registration::claim(registered_path(&dir)?)?;

        let mut connection = Connection::open(dir.join(STORE_FILE_NAME)).map_err(sql_error)?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(sql_error)?;
        // A rollback journal, not WAL: a WAL connection keeps a lock on the file for as long
        // as it is open, and iOS ends a suspended app that holds a lock on a file in a shared
        // container. With a rollback journal the file is locked only during a statement or
        // transaction. One connection writes here, so WAL's concurrent readers gain nothing.
        // With synchronous=FULL a commit is on disk before it returns, and a crash at any
        // point leaves the last committed state: the journal rolls a half-written one back.
        // On Apple systems fsync leaves the data in the drive's cache, where a power loss
        // can take it; fullfsync makes SQLite use F_FULLFSYNC there. Elsewhere it does nothing.
        let journal_mode: String = connection
            .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
            .map_err(sql_error)?;
        if !journal_mode.eq_ignore_ascii_case("delete") {
            return Err(OnchainWalletError::persistence(
                "the store's journal mode could not be set",
            ));
        }
        connection
            .execute_batch("PRAGMA synchronous=FULL; PRAGMA fullfsync=ON; PRAGMA foreign_keys=ON;")
            .map_err(sql_error)?;
        Self::migrate(&mut connection)?;
        Self::check_identity(&mut connection, network, seed_id)?;

        let registered_path = registration
            .keep()
            .ok_or_else(|| OnchainWalletError::internal("store registration was lost"))?;
        Ok(Arc::new(Self {
            connection: Mutex::new(connection),
            registered_path,
            #[cfg(test)]
            fail_writes: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_commits: std::sync::atomic::AtomicBool::new(false),
        }))
    }

    fn migrate(connection: &mut Connection) -> Result<(), OnchainWalletError> {
        let version: u32 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(sql_error)?;
        if version > SCHEMA_VERSION {
            return Err(OnchainWalletError::StoreUnsupportedVersion { found: version });
        }
        // Versions 1 to 3: see `SCHEMA_VERSION`.
        if version != 0 && version < SCHEMA_VERSION {
            return Err(OnchainWalletError::corrupt(
                "the store was written by a development version of this library",
            ));
        }
        if version == 0 {
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_error)?;
            // A file at version 0 that already has tables is not a store this code wrote.
            let tables: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master
                     WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                    [],
                    |row| row.get(0),
                )
                .map_err(sql_error)?;
            if tables != 0 {
                return Err(OnchainWalletError::corrupt(
                    "unexpected tables in an unversioned store",
                ));
            }
            tx.execute_batch(SCHEMA).map_err(sql_error)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                .map_err(sql_error)?;
            tx.commit().map_err(sql_error)?;
        }
        Ok(())
    }

    fn check_identity(
        connection: &mut Connection,
        network: bitcoin::Network,
        seed_id: &str,
    ) -> Result<(), OnchainWalletError> {
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        let stored: Option<(String, String)> = tx
            .query_row(
                "SELECT network, seed_id FROM wallet_meta WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(sql_error)?;
        match stored {
            Some((stored_network, stored_seed_id)) => {
                if stored_network != network_name(network) {
                    return Err(OnchainWalletError::NetworkMismatch);
                }
                if stored_seed_id != seed_id {
                    return Err(OnchainWalletError::SeedMismatch);
                }
            }
            None => {
                // Accounts without the row that names their owner cannot be trusted.
                let accounts: i64 = tx
                    .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
                    .map_err(sql_error)?;
                if accounts != 0 {
                    return Err(OnchainWalletError::corrupt(
                        "accounts without wallet metadata",
                    ));
                }
                tx.execute(
                    "INSERT INTO wallet_meta (id, network, seed_id, created_at)
                     VALUES (1, ?1, ?2, ?3)",
                    params![network_name(network), seed_id, now_secs() as i64],
                )
                .map_err(sql_error)?;
            }
        }
        tx.commit().map_err(sql_error)
    }

    fn connection(&self) -> std::sync::MutexGuard<'_, Connection> {
        // A panic under this lock leaves at most a rolled-back transaction behind.
        lock_or_recover(&self.connection, "onchain wallet store")
    }

    /// Every account the store has data of.
    pub(super) fn accounts(&self) -> Result<Vec<OnchainWalletAccount>, OnchainWalletError> {
        let connection = self.connection();
        let mut statement = connection
            .prepare("SELECT address_type, account_index FROM accounts ORDER BY id")
            .map_err(sql_error)?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
            })
            .map_err(sql_error)?;
        let mut accounts = Vec::new();
        for row in rows {
            let (name, account_index) = row.map_err(sql_error)?;
            let address_type = OnchainAddressType::ALL
                .into_iter()
                .find(|address_type| address_type.storage_name() == name)
                .ok_or_else(|| OnchainWalletError::corrupt("stored account of an unknown type"))?;
            accounts.push(OnchainWalletAccount {
                address_type,
                account_index,
            });
        }
        Ok(accounts)
    }

    /// The account's row, created when it is new.
    pub(super) fn ensure_account(
        &self,
        account: OnchainWalletAccount,
    ) -> Result<AccountRow, OnchainWalletError> {
        let mut connection = self.connection();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        tx.execute(
            "INSERT OR IGNORE INTO accounts (address_type, account_index) VALUES (?1, ?2)",
            params![account.address_type.storage_name(), account.account_index],
        )
        .map_err(sql_error)?;
        let row = tx
            .query_row(
                "SELECT id, last_full_scan_at, last_sync_at FROM accounts
                 WHERE address_type = ?1 AND account_index = ?2",
                params![account.address_type.storage_name(), account.account_index],
                |row| {
                    Ok(AccountRow {
                        id: row.get(0)?,
                        last_full_scan_at: row.get::<_, Option<i64>>(1)?.map(|at| at.max(0) as u64),
                        last_sync_at: row.get::<_, Option<i64>>(2)?.map(|at| at.max(0) as u64),
                    })
                },
            )
            .map_err(sql_error)?;
        tx.commit().map_err(sql_error)?;
        Ok(row)
    }

    /// The account's change sets merged into one, oldest first. Rewrites them as a single row
    /// when there are many; a failed rewrite changes nothing and is only logged.
    pub(super) fn load_changeset(&self, account_id: i64) -> Result<ChangeSet, OnchainWalletError> {
        self.merge_rows(account_id, COMPACT_ROWS_ON_LOAD)
    }

    /// Rewrites the account's change sets as one row.
    pub(super) fn compact(&self, account_id: i64) -> Result<(), OnchainWalletError> {
        self.merge_rows(account_id, 1).map(|_| ())
    }

    fn merge_rows(
        &self,
        account_id: i64,
        compact_above: usize,
    ) -> Result<ChangeSet, OnchainWalletError> {
        let mut connection = self.connection();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        let mut merged = ChangeSet::default();
        let mut last_id = None;
        let mut rows = 0usize;
        {
            let mut statement = tx
                .prepare("SELECT id, data FROM changesets WHERE account_id = ?1 ORDER BY id")
                .map_err(sql_error)?;
            let mut query = statement.query([account_id]).map_err(sql_error)?;
            while let Some(row) = query.next().map_err(sql_error)? {
                let id: i64 = row.get(0).map_err(sql_error)?;
                let data: String = row.get(1).map_err(sql_error)?;
                let changeset: ChangeSet = serde_json::from_str(&data)
                    .map_err(|_| OnchainWalletError::corrupt("unreadable change set"))?;
                merge_checked(&mut merged, changeset)?;
                last_id = Some(id);
                rows += 1;
            }
        }
        if let (true, Some(last_id)) = (rows > compact_above, last_id) {
            let rewrite = || -> Result<(), OnchainWalletError> {
                let data =
                    serde_json::to_string(&merged).map_err(OnchainWalletError::persistence)?;
                // The merged row takes the highest id, so rows keep their order.
                tx.execute(
                    "DELETE FROM changesets WHERE account_id = ?1 AND id <= ?2",
                    params![account_id, last_id],
                )
                .map_err(sql_error)?;
                tx.execute(
                    "INSERT INTO changesets (account_id, data) VALUES (?1, ?2)",
                    params![account_id, data],
                )
                .map_err(sql_error)?;
                Ok(())
            };
            match rewrite() {
                Ok(()) => {
                    if let Err(error) = tx.commit() {
                        log::warn!("onchain wallet: change sets were not compacted: {error}");
                    }
                }
                // Dropping the transaction rolls a partial rewrite back.
                Err(error) => log::warn!("onchain wallet: change sets were not compacted: {error}"),
            }
        }
        Ok(merged)
    }

    /// One account's change set and side writes, as [`Self::write_batch`] writes them.
    #[cfg(test)]
    pub(super) fn append(
        &self,
        account_id: i64,
        changeset: &ChangeSet,
        side_writes: &[SideWrite],
    ) -> Result<(), OnchainWalletError> {
        self.write_batch(
            &[AccountWrite {
                account_id,
                changeset: Some(changeset.clone()),
                side_writes: side_writes.to_vec(),
            }],
            &[],
            &[],
        )
    }

    /// Appends each account's change set, applies its side writes, applies `broadcasts`
    /// and appends `events`, all in one transaction: after a crash either every part is
    /// stored or none is. This is the only write of change sets, side writes, broadcasts
    /// and events.
    pub(super) fn write_batch(
        &self,
        accounts: &[AccountWrite],
        broadcasts: &[BroadcastWrite],
        events: &[OnchainWalletEvent],
    ) -> Result<(), OnchainWalletError> {
        let nothing = accounts
            .iter()
            .all(|account| account.changeset.is_none() && account.side_writes.is_empty());
        if nothing && broadcasts.is_empty() && events.is_empty() {
            return Ok(());
        }
        self.check_writable()?;
        let events = events
            .iter()
            .map(|event| serde_json::to_string(event).map_err(OnchainWalletError::persistence))
            .collect::<Result<Vec<String>, _>>()?;
        let mut encoded = Vec::with_capacity(accounts.len());
        for account in accounts {
            let data = match &account.changeset {
                Some(changeset) => Some(
                    serde_json::to_string(changeset).map_err(OnchainWalletError::persistence)?,
                ),
                None => None,
            };
            encoded.push((account.account_id, data, &account.side_writes));
        }
        let mut connection = self.connection();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        for (account_id, data, side_writes) in encoded {
            if let Some(data) = data {
                let inserted = tx
                    .execute(
                        "INSERT INTO changesets (account_id, data)
                         SELECT id, ?2 FROM accounts WHERE id = ?1",
                        params![account_id, data],
                    )
                    .map_err(sql_error)?;
                if inserted != 1 {
                    return Err(OnchainWalletError::corrupt(
                        "change set for an unknown account",
                    ));
                }
            }
            apply_side_writes(&tx, account_id, side_writes)?;
        }
        for write in broadcasts {
            match write {
                BroadcastWrite::Put(row) => {
                    tx.execute(
                        "INSERT OR REPLACE INTO broadcasts (txid, raw_tx, state, kind,
                             replaces_txid, fee_sats, created_at, last_attempt_at, attempts,
                             payments, missed_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                        params![
                            row.txid.to_string(),
                            bitcoin::consensus::serialize(row.tx.as_ref()),
                            state_name(row),
                            kind_name(row.kind),
                            row.replaces.map(|txid| txid.to_string()),
                            stored_secs(row.fee_sats),
                            stored_secs(row.created_at),
                            stored_secs(row.last_attempt_at),
                            row.attempts,
                            payments_text(&row.payments),
                            row.missed_at.map(stored_secs),
                        ],
                    )
                    .map_err(sql_error)?;
                }
                BroadcastWrite::Retire(txid) => {
                    tx.execute(
                        "UPDATE broadcasts SET state = 'retired', missed_at = NULL
                         WHERE txid = ?1",
                        params![txid.to_string()],
                    )
                    .map_err(sql_error)?;
                }
                BroadcastWrite::Dismiss(txid) => {
                    tx.execute(
                        "UPDATE broadcasts SET state = 'dismissed', missed_at = NULL
                         WHERE txid = ?1",
                        params![txid.to_string()],
                    )
                    .map_err(sql_error)?;
                }
                BroadcastWrite::Delete(txid) => {
                    tx.execute(
                        "DELETE FROM broadcasts WHERE txid = ?1",
                        params![txid.to_string()],
                    )
                    .map_err(sql_error)?;
                }
            }
        }
        for data in events {
            tx.execute("INSERT INTO events (data) VALUES (?1)", params![data])
                .map_err(sql_error)?;
        }
        #[cfg(test)]
        if self.fail_commits.load(std::sync::atomic::Ordering::SeqCst) {
            // Dropping the transaction rolls it back, as a crash before the commit would.
            return Err(OnchainWalletError::persistence("commit failed (test)"));
        }
        tx.commit().map_err(sql_error)
    }

    /// The oldest `limit` events that are not acknowledged, oldest first.
    pub(super) fn pending_events(
        &self,
        limit: u32,
    ) -> Result<Vec<OnchainWalletEvent>, OnchainWalletError> {
        let connection = self.connection();
        let mut statement = connection
            .prepare("SELECT id, data FROM events ORDER BY id LIMIT ?1")
            .map_err(sql_error)?;
        let mut query = statement.query([limit]).map_err(sql_error)?;
        let mut events = Vec::new();
        while let Some(row) = query.next().map_err(sql_error)? {
            let id: i64 = row.get(0).map_err(sql_error)?;
            let data: String = row.get(1).map_err(sql_error)?;
            let bad = || OnchainWalletError::corrupt("unreadable stored event");
            let mut event: OnchainWalletEvent = serde_json::from_str(&data).map_err(|_| bad())?;
            event.id = u64::try_from(id).map_err(|_| bad())?;
            events.push(event);
        }
        Ok(events)
    }

    /// Deletes the events up to `up_to_id`. One that is not there is not an error.
    pub(super) fn acknowledge_events(&self, up_to_id: u64) -> Result<(), OnchainWalletError> {
        self.check_writable()?;
        self.connection()
            .execute(
                "DELETE FROM events WHERE id <= ?1",
                [i64::try_from(up_to_id).unwrap_or(i64::MAX)],
            )
            .map(|_| ())
            .map_err(sql_error)
    }

    /// The stored broadcasts that are tracked, oldest first.
    pub(super) fn load_broadcasts(&self) -> Result<Vec<BroadcastRow>, OnchainWalletError> {
        Ok(self
            .load_all_broadcasts()?
            .into_iter()
            .filter_map(|(row, retired)| retired.is_none().then_some(row))
            .collect())
    }

    /// The stored broadcasts that are tracked no more, by txid.
    pub(super) fn load_retired_broadcasts(&self) -> Result<Vec<RetiredRow>, OnchainWalletError> {
        let mut retired: Vec<RetiredRow> = self
            .load_all_broadcasts()?
            .into_iter()
            .filter_map(|(row, retired)| retired.map(|dismissed| RetiredRow { row, dismissed }))
            .collect();
        retired.sort_by_key(|retired| retired.row.txid);
        Ok(retired)
    }

    /// Every stored broadcast, oldest first. With `Some(dismissed)` for a retired one.
    fn load_all_broadcasts(&self) -> Result<Vec<(BroadcastRow, Option<bool>)>, OnchainWalletError> {
        let connection = self.connection();
        let mut statement = connection
            .prepare(
                "SELECT txid, raw_tx, state, kind, replaces_txid, fee_sats, created_at,
                     last_attempt_at, attempts, payments, missed_at
                 FROM broadcasts ORDER BY created_at, txid",
            )
            .map_err(sql_error)?;
        let mut query = statement.query([]).map_err(sql_error)?;
        let mut rows = Vec::new();
        while let Some(row) = query.next().map_err(sql_error)? {
            let txid: String = row.get(0).map_err(sql_error)?;
            let raw_tx: Vec<u8> = row.get(1).map_err(sql_error)?;
            let state: String = row.get(2).map_err(sql_error)?;
            let kind: String = row.get(3).map_err(sql_error)?;
            let replaces: Option<String> = row.get(4).map_err(sql_error)?;
            let fee_sats: i64 = row.get(5).map_err(sql_error)?;
            let created_at: i64 = row.get(6).map_err(sql_error)?;
            let last_attempt_at: i64 = row.get(7).map_err(sql_error)?;
            let attempts: u32 = row.get(8).map_err(sql_error)?;
            let payments: String = row.get(9).map_err(sql_error)?;
            let missed_at: Option<i64> = row.get(10).map_err(sql_error)?;

            let bad = || OnchainWalletError::corrupt("unreadable stored broadcast");
            let txid: Txid = txid.parse().map_err(|_| bad())?;
            let tx: Transaction = bitcoin::consensus::deserialize(&raw_tx).map_err(|_| bad())?;
            // The stored transaction is sent as it is on a rebroadcast, so it must be the
            // one the row names.
            if tx.compute_txid() != txid {
                return Err(bad());
            }
            // A retired row is tracked again as accepted when a server lists it.
            let accepted = OnchainBroadcastState::Accepted;
            let (state, confirmed, conflicted, retired) = match state.as_str() {
                "unknown" => (OnchainBroadcastState::Unknown, false, false, None),
                "accepted" => (accepted, false, false, None),
                "dropped" => (OnchainBroadcastState::Dropped, false, false, None),
                "confirmed" => (accepted, true, false, None),
                "conflicted" => (OnchainBroadcastState::Dropped, false, true, None),
                "retired" => (accepted, false, false, Some(false)),
                "dismissed" => (accepted, false, false, Some(true)),
                _ => return Err(bad()),
            };
            let kind = match kind.as_str() {
                "send" => OnchainBroadcastKind::Send,
                "send_all" => OnchainBroadcastKind::SendAll,
                "rbf" => OnchainBroadcastKind::FeeBump,
                "cpfp" => OnchainBroadcastKind::Cpfp,
                _ => return Err(bad()),
            };
            let replaces = match replaces {
                Some(replaces) => Some(replaces.parse::<Txid>().map_err(|_| bad())?),
                None => None,
            };
            let payments = payments
                .split(',')
                .map(|payment| payment.parse::<Txid>().map_err(|_| bad()))
                .collect::<Result<Vec<Txid>, _>>()?;
            let row = BroadcastRow {
                txid,
                tx: Arc::new(tx),
                state,
                kind,
                replaces,
                fee_sats: u64::try_from(fee_sats).map_err(|_| bad())?,
                created_at: u64::try_from(created_at).map_err(|_| bad())?,
                last_attempt_at: u64::try_from(last_attempt_at).map_err(|_| bad())?,
                attempts,
                missed_at: match missed_at {
                    Some(at) => Some(u64::try_from(at).map_err(|_| bad())?),
                    None => None,
                },
                confirmed,
                conflicted,
                payments,
            };
            rows.push((row, retired));
        }
        Ok(rows)
    }

    fn check_writable(&self) -> Result<(), OnchainWalletError> {
        #[cfg(test)]
        if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(OnchainWalletError::persistence("disk full (test)"));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn fail_writes(&self, fail: bool) {
        self.fail_writes
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(super) fn fail_commits(&self, fail: bool) {
        self.fail_commits
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(super) fn changeset_rows(&self, account_id: i64) -> usize {
        self.connection()
            .query_row(
                "SELECT COUNT(*) FROM changesets WHERE account_id = ?1",
                [account_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap() as usize
    }

    /// The first column of a query's first row, as text.
    #[cfg(test)]
    pub(super) fn query_for_test(&self, sql: &str) -> String {
        self.connection()
            .query_row(sql, [], |row| {
                row.get::<_, rusqlite::types::Value>(0)
                    .map(|value| match value {
                        rusqlite::types::Value::Text(text) => text,
                        rusqlite::types::Value::Integer(number) => number.to_string(),
                        other => format!("{other:?}"),
                    })
            })
            .unwrap()
    }

    #[cfg(test)]
    pub(super) fn execute_for_test(&self, sql: &str) {
        self.connection().execute_batch(sql).unwrap();
    }
}

fn apply_side_writes(
    tx: &rusqlite::Transaction<'_>,
    account_id: i64,
    side_writes: &[SideWrite],
) -> Result<(), OnchainWalletError> {
    for side_write in side_writes {
        match side_write {
            SideWrite::Synced { full_scan, at } => {
                let at = i64::try_from(*at).unwrap_or(i64::MAX);
                let sql = if *full_scan {
                    "UPDATE accounts SET last_sync_at = ?2, last_full_scan_at = ?2 WHERE id = ?1"
                } else {
                    "UPDATE accounts SET last_sync_at = ?2 WHERE id = ?1"
                };
                tx.execute(sql, params![account_id, at])
                    .map_err(sql_error)?;
            }
        }
    }
    Ok(())
}

/// Merges `next` into `merged`, refusing rows that name another wallet than the ones before.
/// BDK's own merge only asserts this in debug builds.
fn merge_checked(merged: &mut ChangeSet, next: ChangeSet) -> Result<(), OnchainWalletError> {
    let conflict = (merged.descriptor.is_some()
        && next.descriptor.is_some()
        && merged.descriptor != next.descriptor)
        || (merged.change_descriptor.is_some()
            && next.change_descriptor.is_some()
            && merged.change_descriptor != next.change_descriptor)
        || (merged.network.is_some() && next.network.is_some() && merged.network != next.network);
    if conflict {
        return Err(OnchainWalletError::corrupt(
            "change sets of different wallets in one account",
        ));
    }
    merged.merge(next);
    Ok(())
}

/// Deletes the store in the directory `storage_path`, so the next wallet starts empty and a
/// full scan rebuilds it. Fails with `StoreInUse` while a wallet has it open.
pub(super) fn delete_store(storage_path: &str) -> Result<(), OnchainWalletError> {
    let dir = store_dir(storage_path)?;
    if !dir.exists() {
        return Ok(());
    }
    // Held until the files are gone, so no wallet opens the store halfway through.
    let _registration = Registration::claim(registered_path(&dir)?)?;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let file = dir.join(format!("{STORE_FILE_NAME}{suffix}"));
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(OnchainWalletError::persistence(error)),
        }
    }
    Ok(())
}
