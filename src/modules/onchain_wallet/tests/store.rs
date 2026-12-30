use std::sync::Arc;

use bdk_chain::{BlockId, ConfirmationBlockTime, Merge};
use bdk_wallet::ChangeSet;
use bitcoin::hashes::Hash;
use bitcoin::{Amount, BlockHash, Network, OutPoint, ScriptBuf, TxOut, Txid};

use super::super::errors::OnchainWalletError;
use super::super::persister::AccountPersister;
use super::super::store::{
    delete_store, AccountWrite, BroadcastRow, BroadcastWrite, RetiredRow, SideWrite, Store,
    SCHEMA_VERSION, STORE_FILE_NAME,
};
use super::super::types::{
    OnchainAddressType, OnchainBroadcastKind, OnchainBroadcastState, OnchainWalletAccount,
};
use super::super::wallet::onchain_wallet_delete_store;
use super::support::*;

const ACCOUNT: OnchainWalletAccount = OnchainWalletAccount {
    address_type: OnchainAddressType::NativeSegwit,
    account_index: 0,
};

fn open_store(dir: &std::path::Path) -> Result<Arc<Store>, OnchainWalletError> {
    Store::open(dir.to_str().unwrap(), Network::Regtest, "seed-a")
}

fn raw(dir: &std::path::Path) -> rusqlite::Connection {
    rusqlite::Connection::open(dir.join(STORE_FILE_NAME)).unwrap()
}

/// A change set that touches the chain, the graph and the index.
fn changeset(n: u8) -> ChangeSet {
    let mut changeset = ChangeSet::default();
    changeset
        .local_chain
        .blocks
        .insert(u32::from(n), Some(BlockHash::from_byte_array([n; 32])));
    let txid = Txid::from_byte_array([n; 32]);
    changeset.tx_graph.txouts.insert(
        OutPoint::new(txid, 1),
        TxOut {
            value: Amount::from_sat(u64::from(n) * 1000),
            script_pubkey: ScriptBuf::from_bytes(vec![0x51, n]),
        },
    );
    changeset.tx_graph.anchors.insert((
        ConfirmationBlockTime {
            block_id: BlockId {
                height: u32::from(n),
                hash: BlockHash::from_byte_array([n; 32]),
            },
            confirmation_time: 1_700_000_000,
        },
        txid,
    ));
    changeset.tx_graph.last_seen.insert(txid, u64::from(n));
    changeset
}

#[test]
fn a_new_store_has_the_current_schema_version() {
    let dir = tempfile::tempdir().unwrap();
    drop(open_store(dir.path()).unwrap());
    let version: u32 = raw(dir.path())
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION);
    // The same wallet opens it again.
    open_store(dir.path()).unwrap();
}

#[test]
fn a_store_of_another_seed_or_network_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    drop(open_store(dir.path()).unwrap());
    let path = dir.path().to_str().unwrap();
    assert_eq!(
        Store::open(path, Network::Regtest, "seed-b").err(),
        Some(OnchainWalletError::SeedMismatch)
    );
    assert_eq!(
        Store::open(path, Network::Bitcoin, "seed-a").err(),
        Some(OnchainWalletError::NetworkMismatch)
    );
    // A refused open leaves the store free and unchanged.
    open_store(dir.path()).unwrap();
}

#[test]
fn a_store_is_open_once_per_process() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path()).unwrap();
    assert_eq!(
        open_store(dir.path()).err(),
        Some(OnchainWalletError::StoreInUse)
    );
    // The same directory by another spelling is the same store.
    let other_spelling = dir.path().join(".").join("");
    assert_eq!(
        open_store(&other_spelling).err(),
        Some(OnchainWalletError::StoreInUse)
    );
    assert_eq!(
        delete_store(dir.path().to_str().unwrap()),
        Err(OnchainWalletError::StoreInUse)
    );
    drop(store);
    open_store(dir.path()).unwrap();
}

#[test]
fn a_store_from_a_newer_version_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    drop(open_store(dir.path()).unwrap());
    raw(dir.path())
        .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    assert_eq!(
        open_store(dir.path()).err(),
        Some(OnchainWalletError::StoreUnsupportedVersion {
            found: SCHEMA_VERSION + 1
        })
    );
}

#[test]
fn a_store_from_before_the_first_release_is_corrupt_and_can_be_deleted() {
    let dir = tempfile::tempdir().unwrap();
    drop(open_store(dir.path()).unwrap());
    // Builds from before the first release wrote versions 1 and 2, with other tables and
    // columns. Nothing migrates those: the store is refused before a query can fail on a
    // missing column.
    for version in 1..SCHEMA_VERSION {
        raw(dir.path())
            .pragma_update(None, "user_version", version)
            .unwrap();
        assert!(matches!(
            open_store(dir.path()).err(),
            Some(OnchainWalletError::StoreCorrupt { .. })
        ));
    }
    delete_store(dir.path().to_str().unwrap()).unwrap();
    open_store(dir.path()).unwrap();
}

#[test]
fn a_file_that_is_no_database_is_corrupt_and_can_be_deleted() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(STORE_FILE_NAME), vec![0x42; 8192]).unwrap();
    assert!(matches!(
        open_store(dir.path()).err(),
        Some(OnchainWalletError::StoreCorrupt { .. })
    ));
    delete_store(dir.path().to_str().unwrap()).unwrap();
    assert!(!dir.path().join(STORE_FILE_NAME).exists());
    open_store(dir.path()).unwrap();
}

#[test]
fn an_unversioned_database_with_foreign_tables_is_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    raw(dir.path())
        .execute_batch("CREATE TABLE accounts (x INTEGER);")
        .unwrap();
    assert!(matches!(
        open_store(dir.path()).err(),
        Some(OnchainWalletError::StoreCorrupt { .. })
    ));
}

#[test]
fn accounts_without_wallet_metadata_are_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path()).unwrap();
    store.ensure_account(ACCOUNT).unwrap();
    store.execute_for_test("DELETE FROM wallet_meta");
    drop(store);
    assert!(matches!(
        open_store(dir.path()).err(),
        Some(OnchainWalletError::StoreCorrupt { .. })
    ));
}

#[test]
fn deleting_a_missing_store_succeeds_and_an_empty_path_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    delete_store(dir.path().join("nothing-here").to_str().unwrap()).unwrap();
    delete_store(dir.path().to_str().unwrap()).unwrap();
    assert!(matches!(
        delete_store("  "),
        Err(OnchainWalletError::InvalidInput { .. })
    ));
    assert!(matches!(
        Store::open("", Network::Regtest, "seed-a").err(),
        Some(OnchainWalletError::InvalidInput { .. })
    ));
}

#[test]
fn change_sets_survive_json_and_merge_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path()).unwrap();
    let account = store.ensure_account(ACCOUNT).unwrap();
    assert_eq!(account.last_full_scan_at, None);
    assert_eq!(store.ensure_account(ACCOUNT).unwrap().id, account.id);

    let mut expected = ChangeSet::default();
    for n in 1..=5 {
        store.append(account.id, &changeset(n), &[]).unwrap();
        expected.merge(changeset(n));
    }
    // A later row overrides an earlier one, as in memory.
    let mut reorg = ChangeSet::default();
    reorg.local_chain.blocks.insert(5, None);
    store.append(account.id, &reorg, &[]).unwrap();
    expected.merge(reorg);

    assert_eq!(store.load_changeset(account.id).unwrap(), expected);
    assert_eq!(expected.local_chain.blocks.get(&5), Some(&None));
    assert_eq!(store.changeset_rows(account.id), 6);
}

#[test]
fn many_rows_are_compacted_on_load_without_changing_the_result() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path()).unwrap();
    let account = store.ensure_account(ACCOUNT).unwrap();
    let other = store
        .ensure_account(OnchainWalletAccount {
            address_type: OnchainAddressType::Taproot,
            account_index: 3,
        })
        .unwrap();
    store.append(other.id, &changeset(200), &[]).unwrap();

    let mut expected = ChangeSet::default();
    for n in 1..=40 {
        store.append(account.id, &changeset(n), &[]).unwrap();
        expected.merge(changeset(n));
    }
    assert_eq!(store.load_changeset(account.id).unwrap(), expected);
    assert_eq!(store.changeset_rows(account.id), 1);
    // The compacted row reads back the same, and new rows still land after it.
    assert_eq!(store.load_changeset(account.id).unwrap(), expected);
    store.append(account.id, &changeset(41), &[]).unwrap();
    expected.merge(changeset(41));
    drop(store);
    let store = open_store(dir.path()).unwrap();
    assert_eq!(store.load_changeset(account.id).unwrap(), expected);
    // Another account's rows are untouched.
    assert_eq!(store.load_changeset(other.id).unwrap(), changeset(200));

    store.compact(account.id).unwrap();
    assert_eq!(store.changeset_rows(account.id), 1);
    assert_eq!(store.load_changeset(account.id).unwrap(), expected);
}

#[test]
fn an_unreadable_change_set_is_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path()).unwrap();
    let account = store.ensure_account(ACCOUNT).unwrap();
    store.append(account.id, &changeset(1), &[]).unwrap();
    store.execute_for_test("INSERT INTO changesets (account_id, data) VALUES (1, '{not json')");
    assert!(matches!(
        store.load_changeset(account.id),
        Err(OnchainWalletError::StoreCorrupt { .. })
    ));
    // A column of the wrong type is corrupt too, not a retryable write error.
    store.execute_for_test(
        "DELETE FROM changesets; INSERT INTO changesets (account_id, data) VALUES (1, x'00ff')",
    );
    assert!(matches!(
        store.load_changeset(account.id),
        Err(OnchainWalletError::StoreCorrupt { .. })
    ));
}

#[test]
fn change_sets_of_two_networks_in_one_account_are_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path()).unwrap();
    let account = store.ensure_account(ACCOUNT).unwrap();
    for network in [Network::Regtest, Network::Bitcoin] {
        let changeset = ChangeSet {
            network: Some(network),
            ..Default::default()
        };
        store.append(account.id, &changeset, &[]).unwrap();
    }
    assert!(matches!(
        store.load_changeset(account.id),
        Err(OnchainWalletError::StoreCorrupt { .. })
    ));
}

#[test]
fn a_change_set_for_an_unknown_account_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path()).unwrap();
    assert!(matches!(
        store.append(99, &changeset(1), &[]),
        Err(OnchainWalletError::StoreCorrupt { .. })
    ));
}

#[test]
fn sync_times_commit_with_their_change_set_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path()).unwrap();
    let account = store.ensure_account(ACCOUNT).unwrap();

    store.fail_writes(true);
    let synced = [SideWrite::Synced {
        full_scan: true,
        at: 111,
    }];
    assert!(matches!(
        store.append(account.id, &changeset(1), &synced),
        Err(OnchainWalletError::Persistence { .. })
    ));
    assert_eq!(store.changeset_rows(account.id), 0);
    assert_eq!(store.ensure_account(ACCOUNT).unwrap().last_sync_at, None);

    store.fail_writes(false);
    store.append(account.id, &changeset(1), &synced).unwrap();
    let row = store.ensure_account(ACCOUNT).unwrap();
    assert_eq!(
        (row.last_full_scan_at, row.last_sync_at),
        (Some(111), Some(111))
    );

    let incremental = [SideWrite::Synced {
        full_scan: false,
        at: 222,
    }];
    store
        .write_batch(
            &[AccountWrite {
                account_id: account.id,
                changeset: None,
                side_writes: incremental.to_vec(),
            }],
            &[],
            &[],
        )
        .unwrap();
    let row = store.ensure_account(ACCOUNT).unwrap();
    assert_eq!(
        (row.last_full_scan_at, row.last_sync_at),
        (Some(111), Some(222))
    );
}

fn account_write(account_id: i64, n: u8) -> AccountWrite {
    AccountWrite {
        account_id,
        changeset: Some(changeset(n)),
        side_writes: Vec::new(),
    }
}

#[test]
fn a_batch_commits_side_writes_with_their_change_set_and_the_broadcasts() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path()).unwrap();
    let account = store.ensure_account(ACCOUNT).unwrap();
    let row = broadcast_row(
        1,
        OnchainBroadcastState::Unknown,
        OnchainBroadcastKind::Send,
    );
    let put = [BroadcastWrite::Put(row.clone())];
    let synced = |at| AccountWrite {
        account_id: account.id,
        changeset: Some(changeset(1)),
        side_writes: vec![SideWrite::Synced {
            full_scan: true,
            at,
        }],
    };

    // A commit that fails stores none of the three.
    store.fail_commits(true);
    assert!(store.write_batch(&[synced(111)], &put, &[]).is_err());
    store.fail_commits(false);
    assert_eq!(store.changeset_rows(account.id), 0);
    assert_eq!(store.ensure_account(ACCOUNT).unwrap().last_sync_at, None);
    assert_eq!(store.load_broadcasts(), Ok(Vec::new()));

    store.write_batch(&[synced(111)], &put, &[]).unwrap();
    assert_eq!(store.changeset_rows(account.id), 1);
    let stored = store.ensure_account(ACCOUNT).unwrap();
    assert_eq!(
        (stored.last_full_scan_at, stored.last_sync_at),
        (Some(111), Some(111))
    );
    assert_eq!(store.load_broadcasts().unwrap(), vec![row]);

    // Side writes with no change set to go with are written too.
    let alone = AccountWrite {
        account_id: account.id,
        changeset: None,
        side_writes: vec![SideWrite::Synced {
            full_scan: false,
            at: 222,
        }],
    };
    store.write_batch(&[alone], &[], &[]).unwrap();
    assert_eq!(store.changeset_rows(account.id), 1);
    assert_eq!(
        store.ensure_account(ACCOUNT).unwrap().last_sync_at,
        Some(222)
    );
}

#[tokio::test]
async fn the_exported_delete_removes_the_store_and_its_sidecar_files() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    wallet.clone().new_address().await.unwrap();
    let path = dir.path().to_str().unwrap().to_string();
    assert_eq!(
        onchain_wallet_delete_store(path.clone()).await,
        Err(OnchainWalletError::StoreInUse)
    );
    wallet.stop().await.unwrap();
    onchain_wallet_delete_store(path).await.unwrap();
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn the_store_uses_a_rollback_journal_with_full_sync() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path()).unwrap();
    let account = store.ensure_account(ACCOUNT).unwrap();
    store.append(account.id, &changeset(1), &[]).unwrap();
    let pragma = |name: &str| store.query_for_test(&format!("PRAGMA {name}"));
    assert_eq!(pragma("journal_mode"), "delete");
    // 2 is FULL.
    assert_eq!(pragma("synchronous"), "2");
    assert_eq!(pragma("fullfsync"), "1");
    drop(store);
    for suffix in ["-wal", "-shm", "-journal"] {
        assert!(!dir
            .path()
            .join(format!("{STORE_FILE_NAME}{suffix}"))
            .exists());
    }
}

#[test]
fn a_store_left_in_wal_mode_is_converted() {
    let dir = tempfile::tempdir().unwrap();
    drop(open_store(dir.path()).unwrap());
    {
        let connection = raw(dir.path());
        let mode: String = connection
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }
    drop(open_store(dir.path()).unwrap());
    let mode: String = raw(dir.path())
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
}

/// The files as a crash in the middle of a write leaves them: the database partly
/// overwritten and the journal beside it.
#[test]
fn a_crash_in_the_middle_of_a_write_leaves_the_last_committed_state() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path()).unwrap();
    let account = store.ensure_account(ACCOUNT).unwrap();
    let mut expected = ChangeSet::default();
    for n in 1..=3 {
        store.append(account.id, &changeset(n), &[]).unwrap();
        expected.merge(changeset(n));
    }
    let file = dir.path().join(STORE_FILE_NAME);
    let journal = dir.path().join(format!("{STORE_FILE_NAME}-journal"));
    let committed = std::fs::read(&file).unwrap();

    // A transaction that deletes what is there and writes much more than the page cache
    // holds, so SQLite has already overwritten pages of the file when the "crash" comes.
    store.execute_for_test(
        "PRAGMA cache_size=4;
         BEGIN IMMEDIATE;
         DELETE FROM changesets;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 400)
         INSERT INTO changesets (account_id, data) SELECT 1, hex(randomblob(2000)) FROM n;
         UPDATE accounts SET last_sync_at = 999;",
    );
    let crashed = tempfile::tempdir().unwrap();
    let torn = std::fs::read(&file).unwrap();
    assert_ne!(torn, committed, "the transaction did not reach the file");
    assert!(std::fs::metadata(&journal).unwrap().len() > 0);
    std::fs::copy(&file, crashed.path().join(STORE_FILE_NAME)).unwrap();
    std::fs::copy(
        &journal,
        crashed.path().join(format!("{STORE_FILE_NAME}-journal")),
    )
    .unwrap();
    store.execute_for_test("ROLLBACK;");

    // Opening the crashed copy rolls the half-written transaction back.
    let recovered = open_store(crashed.path()).unwrap();
    let row = recovered.ensure_account(ACCOUNT).unwrap();
    assert_eq!(row.last_sync_at, None);
    assert_eq!(recovered.changeset_rows(row.id), 3);
    assert_eq!(recovered.load_changeset(row.id).unwrap(), expected);
    // The original, which did not crash, has the same.
    assert_eq!(store.load_changeset(account.id).unwrap(), expected);
}

fn broadcast_row(n: u8, state: OnchainBroadcastState, kind: OnchainBroadcastKind) -> BroadcastRow {
    let tx = bitcoin::Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![bitcoin::TxIn {
            previous_output: OutPoint::new(Txid::from_byte_array([n; 32]), 0),
            ..Default::default()
        }],
        output: vec![TxOut {
            value: Amount::from_sat(u64::from(n) * 1000),
            script_pubkey: ScriptBuf::from_bytes(vec![0x51, n]),
        }],
    };
    BroadcastRow {
        txid: tx.compute_txid(),
        tx: Arc::new(tx),
        state,
        kind,
        replaces: n.is_multiple_of(2).then(|| Txid::from_byte_array([n; 32])),
        fee_sats: u64::from(n) * 10,
        created_at: 1_000 + u64::from(n),
        last_attempt_at: 2_000 + u64::from(n),
        attempts: u32::from(n),
        missed_at: (n > 2).then_some(3_000 + u64::from(n)),
        confirmed: false,
        conflicted: false,
        payments: vec![
            Txid::from_byte_array([n; 32]),
            Txid::from_byte_array([0xaa; 32]),
        ],
    }
}

#[test]
fn broadcasts_are_stored_replaced_and_deleted() {
    use OnchainBroadcastKind::{Cpfp, FeeBump, Send, SendAll};
    use OnchainBroadcastState::{Accepted, Unknown};

    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path()).unwrap();
    assert_eq!(store.load_broadcasts(), Ok(Vec::new()));

    let rows = vec![
        broadcast_row(1, Unknown, Send),
        broadcast_row(2, Accepted, SendAll),
        broadcast_row(3, Unknown, FeeBump),
        broadcast_row(4, Accepted, Cpfp),
    ];
    let puts: Vec<BroadcastWrite> = rows.iter().cloned().map(BroadcastWrite::Put).collect();
    store.write_batch(&[], &puts, &[]).unwrap();
    assert_eq!(store.load_broadcasts().unwrap(), rows);

    // A second put of a txid replaces its row; a delete of an unknown txid is nothing.
    let mut updated = rows[0].clone();
    updated.state = Accepted;
    updated.attempts = 9;
    store
        .write_batch(
            &[],
            &[
                BroadcastWrite::Put(updated.clone()),
                BroadcastWrite::Delete(rows[1].txid),
                BroadcastWrite::Delete(Txid::from_byte_array([0xee; 32])),
            ],
            &[],
        )
        .unwrap();
    let expected = vec![updated, rows[2].clone(), rows[3].clone()];
    assert_eq!(store.load_broadcasts().unwrap(), expected);

    // They are read back by a new process.
    drop(store);
    let store = open_store(dir.path()).unwrap();
    assert_eq!(store.load_broadcasts().unwrap(), expected);

    // A retired row is tracked no more and keeps its transaction, until it is deleted.
    // Retiring an unknown txid is nothing.
    assert_eq!(store.load_retired_broadcasts(), Ok(Vec::new()));
    store
        .write_batch(
            &[],
            &[
                BroadcastWrite::Retire(rows[2].txid),
                BroadcastWrite::Retire(Txid::from_byte_array([0xee; 32])),
            ],
            &[],
        )
        .unwrap();
    drop(store);
    let store = open_store(dir.path()).unwrap();
    assert_eq!(
        store.load_broadcasts().unwrap(),
        vec![expected[0].clone(), rows[3].clone()]
    );
    // What the row was is not kept: tracked again, it is one a server lists.
    let mut retired = rows[2].clone();
    assert!(retired.missed_at.is_some());
    retired.state = OnchainBroadcastState::Accepted;
    retired.missed_at = None;
    assert_eq!(
        store.load_retired_broadcasts().unwrap(),
        vec![RetiredRow {
            row: retired.clone(),
            dismissed: false
        }]
    );
    // Dismissed, it is still kept, and marked.
    store
        .write_batch(&[], &[BroadcastWrite::Dismiss(rows[2].txid)], &[])
        .unwrap();
    assert_eq!(
        store.load_retired_broadcasts().unwrap(),
        vec![RetiredRow {
            row: retired,
            dismissed: true
        }]
    );
    store
        .write_batch(&[], &[BroadcastWrite::Delete(rows[2].txid)], &[])
        .unwrap();
    assert_eq!(store.load_retired_broadcasts(), Ok(Vec::new()));
    // A row put again under a retired txid is tracked again.
    store
        .write_batch(&[], &[BroadcastWrite::Retire(rows[3].txid)], &[])
        .unwrap();
    store
        .write_batch(&[], &[BroadcastWrite::Put(rows[3].clone())], &[])
        .unwrap();
    assert_eq!(store.load_retired_broadcasts(), Ok(Vec::new()));
    assert_eq!(
        store.load_broadcasts().unwrap(),
        vec![expected[0].clone(), rows[3].clone()]
    );
}

#[test]
fn a_broadcast_commits_with_its_change_sets_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path()).unwrap();
    let account = store.ensure_account(ACCOUNT).unwrap();
    let row = broadcast_row(
        1,
        OnchainBroadcastState::Unknown,
        OnchainBroadcastKind::Send,
    );
    let put = [BroadcastWrite::Put(row.clone())];

    // The write fails at its start, at its end, and on a change set no account takes.
    store.fail_writes(true);
    assert!(matches!(
        store.write_batch(&[account_write(account.id, 1)], &put, &[]),
        Err(OnchainWalletError::Persistence { .. })
    ));
    store.fail_writes(false);
    store.fail_commits(true);
    assert!(matches!(
        store.write_batch(&[account_write(account.id, 1)], &put, &[]),
        Err(OnchainWalletError::Persistence { .. })
    ));
    store.fail_commits(false);
    assert!(store
        .write_batch(
            &[account_write(account.id, 1), account_write(99, 2)],
            &put,
            &[]
        )
        .is_err());
    assert_eq!(store.changeset_rows(account.id), 0);
    assert_eq!(store.load_broadcasts(), Ok(Vec::new()));

    store
        .write_batch(&[account_write(account.id, 1)], &put, &[])
        .unwrap();
    assert_eq!(store.changeset_rows(account.id), 1);
    assert_eq!(store.load_broadcasts().unwrap(), vec![row.clone()]);

    // A delete that fails with its change set leaves the row.
    store.fail_commits(true);
    assert!(store
        .write_batch(
            &[account_write(account.id, 2)],
            &[BroadcastWrite::Delete(row.txid)],
            &[]
        )
        .is_err());
    store.fail_commits(false);
    assert_eq!(store.changeset_rows(account.id), 1);
    assert_eq!(store.load_broadcasts().unwrap(), vec![row]);
    // Nothing to write is no write.
    store.fail_writes(true);
    assert_eq!(store.write_batch(&[], &[], &[]), Ok(()));
}

#[test]
fn a_stored_broadcast_that_cannot_be_read_is_corrupt() {
    for damage in [
        "UPDATE broadcasts SET state = 'sent'",
        "UPDATE broadcasts SET kind = 'gift'",
        "UPDATE broadcasts SET raw_tx = x'00'",
        "UPDATE broadcasts SET txid = 'zz'",
        "UPDATE broadcasts SET replaces_txid = 'zz'",
        // A transaction filed under another one's id.
        "UPDATE broadcasts SET txid =
            '1111111111111111111111111111111111111111111111111111111111111111'",
        "UPDATE broadcasts SET attempts = -1",
        "UPDATE broadcasts SET fee_sats = -5",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path()).unwrap();
        let row = broadcast_row(
            1,
            OnchainBroadcastState::Unknown,
            OnchainBroadcastKind::Send,
        );
        store
            .write_batch(&[], &[BroadcastWrite::Put(row)], &[])
            .unwrap();
        store.execute_for_test(damage);
        assert!(
            matches!(
                store.load_broadcasts(),
                Err(OnchainWalletError::StoreCorrupt { .. })
            ),
            "{damage}"
        );
    }
}

#[test]
fn a_persister_writes_only_the_change_set_that_creates_its_account() {
    use bdk_wallet::WalletPersister;

    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path()).unwrap();
    let account = store.ensure_account(ACCOUNT).unwrap();
    let mut persister = AccountPersister::new(Arc::clone(&store), account.id);
    // Not asked what is stored yet: nothing says the account is being created.
    assert!(AccountPersister::persist(&mut persister, &changeset(1)).is_err());
    assert_eq!(store.changeset_rows(account.id), 0);

    assert!(AccountPersister::initialize(&mut persister)
        .unwrap()
        .is_empty());
    AccountPersister::persist(&mut persister, &changeset(1)).unwrap();
    assert_eq!(store.changeset_rows(account.id), 1);
    // Every later change goes out with the wallet's one write, with the rows that belong
    // to it. A lone change set here would reach the disk without them.
    assert!(matches!(
        AccountPersister::persist(&mut persister, &changeset(2)),
        Err(OnchainWalletError::Internal { .. })
    ));
    assert_eq!(store.changeset_rows(account.id), 1);
}
