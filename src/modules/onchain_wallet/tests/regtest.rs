//! Tests against a real regtest chain: bitcoind and electrs from bitkit-docker
//! (`docker compose up -d bitcoind electrs`). Run them with
//! `cargo test --lib modules::onchain_wallet::tests::regtest -- --ignored --test-threads=1`.
//!
//! `ONCHAIN_WALLET_ELECTRUM` and `ONCHAIN_WALLET_BITCOIND_RPC` override the defaults below.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::super::errors::OnchainWalletError;
use super::super::types::*;
use super::super::wallet::{onchain_wallet_delete_store, OnchainWallet};
use super::send::at_the_rate_named;
use crate::onchain::Network as CoreNetwork;

use OnchainAddressType::{Legacy, NativeSegwit, NestedSegwit, Taproot};

const WAIT: Duration = Duration::from_secs(90);

fn electrum_url() -> String {
    std::env::var("ONCHAIN_WALLET_ELECTRUM").unwrap_or_else(|_| "tcp://127.0.0.1:60001".into())
}

async fn rpc(method: &str, params: Value) -> Value {
    let url = std::env::var("ONCHAIN_WALLET_BITCOIND_RPC")
        .unwrap_or_else(|_| "http://127.0.0.1:43782".into());
    let response: Value = reqwest::Client::new()
        .post(url)
        .basic_auth("polaruser", Some("polarpass"))
        .json(&json!({ "jsonrpc": "1.0", "id": "onchain-wallet-test", "method": method, "params": params }))
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .expect("bitcoind RPC is not reachable")
        .json()
        .await
        .unwrap();
    assert!(
        response["error"].is_null(),
        "{method}: {}",
        response["error"]
    );
    response["result"].clone()
}

async fn mine(blocks: u32) {
    let address = rpc("getnewaddress", json!([])).await;
    rpc("generatetoaddress", json!([blocks, address])).await;
    server_has_the_tip().await;
}

/// Makes sure bitcoind's own wallet can pay, on a chain young enough for a block to pay
/// its miner. Regtest halves the reward every 150 blocks: on an old chain mining adds
/// blocks and no coins, and a wallet that ran dry needs a new chain.
async fn fund_bitcoind() {
    let young = rpc("getblockcount", json!([])).await.as_u64().unwrap_or(0) < 1_000;
    if young && rpc("getbalance", json!([])).await.as_f64().unwrap_or(0.0) < 1.0 {
        mine(101).await;
    }
}

/// Sends what `wallet` has left back to the node, whose coins the tests share.
async fn give_back(wallet: &Arc<OnchainWallet>) {
    let node = node_address().await;
    let sent = at_the_rate_named(rate(1), |rate| {
        wallet.clone().send_all_to_address(node.clone(), rate, None)
    })
    .await;
    if sent.is_ok() {
        mine(1).await;
    }
}

async fn send(address: &str, sats: u64) -> String {
    let btc = format!("{}.{:08}", sats / 100_000_000, sats % 100_000_000);
    rpc("sendtoaddress", json!([address, btc]))
        .await
        .as_str()
        .unwrap()
        .to_string()
}

fn new_mnemonic() -> String {
    let entropy: [u8; 16] = rand::random();
    bip39::Mnemonic::from_entropy(&entropy).unwrap().to_string()
}

fn config(monitor: Vec<OnchainAddressType>) -> OnchainWalletConfig {
    OnchainWalletConfig {
        address_type: NativeSegwit,
        address_types_to_monitor: monitor,
        onchain_wallet_accounts: Vec::new(),
        include_untrusted_pending_in_spendable: false,
    }
}

async fn open(
    mnemonic: &str,
    config: OnchainWalletConfig,
    electrum_url: String,
    dir: &std::path::Path,
) -> Arc<OnchainWallet> {
    OnchainWallet::open(
        mnemonic.to_string(),
        None,
        CoreNetwork::Regtest,
        config,
        electrum_url,
        dir.to_str().unwrap().to_string(),
    )
    .await
    .unwrap()
}

/// Syncs until `done` holds for the balance. electrs indexes the mempool and new blocks a
/// moment after bitcoind has them.
async fn sync_until(
    wallet: &Arc<OnchainWallet>,
    what: &str,
    done: impl Fn(&OnchainWalletBalance) -> bool,
) -> OnchainWalletBalance {
    let started = Instant::now();
    loop {
        wallet.clone().sync().await.unwrap();
        let balance = wallet.clone().balance().await.unwrap();
        if done(&balance) {
            return balance;
        }
        assert!(
            started.elapsed() < WAIT,
            "timed out waiting for {what}: {balance:?}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_load_sync_full_scan_and_balance() {
    fund_bitcoind().await;
    let dir = tempfile::tempdir().unwrap();
    let mnemonic = new_mnemonic();
    let all_types = vec![Legacy, NestedSegwit, Taproot];
    let wallet = open(
        &mnemonic,
        config(all_types.clone()),
        electrum_url(),
        dir.path(),
    )
    .await;

    // Load: nothing but the store, an empty wallet at the genesis block.
    assert_eq!(
        wallet.clone().balance().await.unwrap(),
        OnchainWalletBalance::default()
    );
    assert_eq!(wallet.clone().status().await.unwrap().tip_height, 0);

    // The first sync full scans every account and reaches the node's tip.
    let first = wallet.clone().sync().await.unwrap();
    assert_eq!(first.synced_accounts.len(), 4);
    assert!(first
        .synced_accounts
        .iter()
        .all(|a| a.kind == OnchainSyncKind::FullScan));
    let node_height = rpc("getblockcount", json!([])).await.as_u64().unwrap() as u32;
    assert_eq!(first.tip_height, node_height);
    let second = wallet.clone().sync().await.unwrap();
    assert!(second
        .synced_accounts
        .iter()
        .all(|a| a.kind == OnchainSyncKind::Incremental));

    // One payment per address type, and one to a derived account.
    let xpub = wallet
        .clone()
        .export_onchain_wallet_account_xpub(NativeSegwit, 1)
        .await
        .unwrap();
    wallet
        .clone()
        .add_onchain_wallet_account(NativeSegwit, 1, xpub.clone())
        .await
        .unwrap();
    let mut expected = Vec::new();
    for (address_type, sats) in [
        (Legacy, 110_000),
        (NestedSegwit, 120_000),
        (NativeSegwit, 130_000),
        (Taproot, 140_000),
    ] {
        let address = wallet
            .clone()
            .new_address_for_type(address_type)
            .await
            .unwrap();
        send(&address, sats).await;
        expected.push((address_type, 0, sats));
    }
    let derived = wallet
        .clone()
        .new_address_for_account(NativeSegwit, 1)
        .await
        .unwrap();
    send(&derived, 150_000).await;
    expected.push((NativeSegwit, 1, 150_000));
    let total: u64 = expected.iter().map(|(_, _, sats)| sats).sum();

    // Unconfirmed: seen in the mempool, not spendable (received from someone else).
    let pending = sync_until(&wallet, "mempool payments", |b| {
        b.untrusted_pending_sats == total
    })
    .await;
    assert_eq!(
        (
            pending.total_sats,
            pending.spendable_sats,
            pending.confirmed_sats
        ),
        (total, 0, 0)
    );
    assert!(wallet
        .clone()
        .list_transactions()
        .await
        .unwrap()
        .iter()
        .all(|tx| !tx.is_confirmed));

    mine(1).await;
    let confirmed = sync_until(&wallet, "confirmations", |b| b.confirmed_sats == total).await;
    assert_eq!(
        (
            confirmed.total_sats,
            confirmed.spendable_sats,
            confirmed.untrusted_pending_sats
        ),
        (total, total, 0)
    );
    for (address_type, account_index, sats) in &expected {
        assert_eq!(
            wallet
                .clone()
                .get_balance_for_onchain_wallet_account(*address_type, *account_index)
                .await
                .unwrap(),
            OnchainAddressTypeBalance {
                total_sats: *sats,
                spendable_sats: *sats
            }
        );
    }
    let tip = rpc("getblockcount", json!([])).await.as_u64().unwrap() as u32;
    let transactions = wallet.clone().list_transactions().await.unwrap();
    assert_eq!(transactions.len(), 5);
    for transaction in &transactions {
        assert_eq!(transaction.confirmation_height, Some(tip));
        assert!(transaction.amount_sats > 0);
        // The server gave the previous outputs, so the fee is known.
        assert!(transaction.fee_sats.unwrap() > 0);
    }
    let utxos = wallet.clone().list_utxos().await.unwrap();
    assert_eq!(utxos.iter().map(|utxo| utxo.value_sats).sum::<u64>(), total);
    assert!(utxos.iter().all(|utxo| utxo.is_confirmed));
    let status = wallet.clone().status().await.unwrap();
    assert_eq!(status.tip_height, tip);
    assert_eq!(
        status.tip_hash,
        rpc("getbestblockhash", json!([])).await.as_str().unwrap()
    );
    wallet.stop().await.unwrap();

    // Load with no network: a server that refuses connections. The balance, transactions
    // and addresses are the stored ones.
    let mut with_account = config(all_types.clone());
    with_account.onchain_wallet_accounts = vec![OnchainWalletAccountConfig {
        address_type: NativeSegwit,
        account_index: 1,
        xpub: xpub.clone(),
    }];
    let offline = open(
        &mnemonic,
        with_account.clone(),
        "tcp://127.0.0.1:9".into(),
        dir.path(),
    )
    .await;
    assert_eq!(offline.clone().balance().await.unwrap(), confirmed);
    assert_eq!(
        offline.clone().list_transactions().await.unwrap(),
        transactions
    );
    assert_eq!(offline.clone().status().await.unwrap().tip_height, tip);
    assert_eq!(
        offline
            .clone()
            .new_address_info_for_type(Taproot)
            .await
            .unwrap()
            .index,
        1
    );
    let failed = offline.clone().sync().await.unwrap_err();
    assert!(
        matches!(
            failed,
            OnchainWalletError::Connection { .. } | OnchainWalletError::Timeout
        ),
        "{failed:?}"
    );
    assert_eq!(offline.clone().balance().await.unwrap(), confirmed);

    // The server changes without reopening; the stored wallet syncs incrementally.
    offline
        .clone()
        .set_electrum_server(electrum_url())
        .await
        .unwrap();
    let resumed = offline.clone().sync().await.unwrap();
    assert_eq!(resumed.synced_accounts.len(), 5);
    assert!(resumed
        .synced_accounts
        .iter()
        .all(|a| a.kind == OnchainSyncKind::Incremental));
    assert_eq!(offline.clone().balance().await.unwrap(), confirmed);
    offline.stop().await.unwrap();

    // Restore: the store is gone, a full scan finds every account's funds again.
    onchain_wallet_delete_store(dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let restored = open(&mnemonic, with_account, electrum_url(), dir.path()).await;
    assert_eq!(restored.clone().balance().await.unwrap().total_sats, 0);
    let scan = restored.clone().full_scan(None).await.unwrap();
    assert_eq!(scan.synced_accounts.len(), 5);
    assert_eq!(restored.clone().balance().await.unwrap(), confirmed);
    // The scan revealed the used addresses, so the next one is new.
    assert_eq!(
        restored
            .clone()
            .new_address_info_for_type(Taproot)
            .await
            .unwrap()
            .index,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_spend_and_a_new_block_reach_an_incremental_sync() {
    fund_bitcoind().await;
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        dir.path(),
    )
    .await;
    wallet.clone().sync().await.unwrap();
    let address = wallet.clone().new_address().await.unwrap();
    send(&address, 200_000).await;
    mine(1).await;
    sync_until(&wallet, "the first payment", |b| {
        b.confirmed_sats == 200_000
    })
    .await;

    // A second payment to the same address, found by an incremental sync alone.
    send(&address, 50_000).await;
    sync_until(&wallet, "the second payment", |b| {
        b.untrusted_pending_sats == 50_000
    })
    .await;
    mine(3).await;
    let balance = sync_until(&wallet, "its confirmation", |b| b.confirmed_sats == 250_000).await;
    assert_eq!(balance.total_sats, 250_000);
    let node_height = rpc("getblockcount", json!([])).await.as_u64().unwrap() as u32;
    assert_eq!(
        wallet.clone().status().await.unwrap().tip_height,
        node_height
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_server_of_another_network_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let wallet = OnchainWallet::open(
        new_mnemonic(),
        Some("passphrase".into()),
        CoreNetwork::Testnet,
        config(Vec::new()),
        electrum_url(),
        dir.path().to_str().unwrap().to_string(),
    )
    .await
    .unwrap();
    assert_eq!(
        wallet.clone().sync().await,
        Err(OnchainWalletError::ServerNetworkMismatch)
    );
    assert_eq!(
        wallet.clone().balance().await.unwrap(),
        OnchainWalletBalance::default()
    );
    assert_eq!(wallet.status().await.unwrap().latest_sync_timestamp, None);
}

#[tokio::test]
async fn the_exported_constructor_refuses_a_bad_mnemonic() {
    let dir = tempfile::tempdir().unwrap();
    let result = OnchainWallet::open(
        "not a mnemonic".into(),
        None,
        CoreNetwork::Regtest,
        config(Vec::new()),
        electrum_url(),
        dir.path().to_str().unwrap().to_string(),
    )
    .await;
    assert_eq!(result.err(), Some(OnchainWalletError::InvalidMnemonic));
    // Nothing was created for a wallet that never opened.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// Runs several calls in one request, so bitcoind does them back to back.
async fn rpc_batch(calls: Vec<(&str, Value)>) -> Vec<Value> {
    let url = std::env::var("ONCHAIN_WALLET_BITCOIND_RPC")
        .unwrap_or_else(|_| "http://127.0.0.1:43782".into());
    let body: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(id, (method, params))| {
            json!({ "jsonrpc": "1.0", "id": id, "method": method, "params": params })
        })
        .collect();
    let responses: Vec<Value> = reqwest::Client::new()
        .post(url)
        .basic_auth("polaruser", Some("polarpass"))
        .json(&body)
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .expect("bitcoind RPC is not reachable")
        .json()
        .await
        .unwrap();
    for (response, (method, _)) in responses.iter().zip(&calls) {
        assert!(
            response["error"].is_null(),
            "{method}: {}",
            response["error"]
        );
    }
    responses
        .into_iter()
        .map(|response| response["result"].clone())
        .collect()
}

/// Syncs until `done` holds for the balance and the transaction list.
async fn sync_until_listed(
    wallet: &Arc<OnchainWallet>,
    what: &str,
    done: impl Fn(&OnchainWalletBalance, &[OnchainWalletTransaction]) -> bool,
) -> (OnchainWalletBalance, Vec<OnchainWalletTransaction>) {
    let started = Instant::now();
    loop {
        wallet.clone().sync().await.unwrap();
        let balance = wallet.clone().balance().await.unwrap();
        let transactions = wallet.clone().list_transactions().await.unwrap();
        if done(&balance, &transactions) {
            return (balance, transactions);
        }
        assert!(
            started.elapsed() < WAIT,
            "timed out waiting for {what}: {balance:?} {transactions:?}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_replaced_incoming_payment_is_listed_once() {
    fund_bitcoind().await;
    let dir = tempfile::tempdir().unwrap();
    let mnemonic = new_mnemonic();
    let wallet = open(&mnemonic, config(Vec::new()), electrum_url(), dir.path()).await;
    wallet.clone().sync().await.unwrap();
    let address = wallet.clone().new_address().await.unwrap();

    // A replaceable payment, seen in the mempool.
    let original = rpc(
        "sendtoaddress",
        json!([address, "0.00100000", "", "", false, true]),
    )
    .await
    .as_str()
    .unwrap()
    .to_string();
    sync_until_listed(&wallet, "the payment", |balance, transactions| {
        balance.untrusted_pending_sats == 100_000
            && transactions.iter().any(|tx| tx.txid == original)
    })
    .await;

    // The sender bumps its fee: another transaction pays the same address.
    let replacement = rpc("bumpfee", json!([original])).await["txid"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(replacement, original);
    let (balance, transactions) =
        sync_until_listed(&wallet, "the replacement alone", |_, transactions| {
            transactions.len() == 1 && transactions[0].txid == replacement
        })
        .await;
    // The payment counts once.
    assert_eq!(
        (balance.total_sats, balance.untrusted_pending_sats),
        (100_000, 100_000)
    );
    assert!(!transactions[0].is_confirmed);
    assert_eq!(transactions[0].amount_sats, 100_000);
    assert_eq!(wallet.clone().list_utxos().await.unwrap().len(), 1);

    // The same view comes back from the store.
    wallet.clone().stop().await.unwrap();
    let wallet = open(&mnemonic, config(Vec::new()), electrum_url(), dir.path()).await;
    assert_eq!(wallet.clone().balance().await.unwrap(), balance);
    assert_eq!(
        wallet.clone().list_transactions().await.unwrap(),
        transactions
    );

    mine(1).await;
    let (balance, transactions) = sync_until_listed(&wallet, "its confirmation", |balance, _| {
        balance.confirmed_sats == 100_000
    })
    .await;
    assert_eq!(balance.total_sats, 100_000);
    assert_eq!(transactions.len(), 1);
    assert_eq!(transactions[0].txid, replacement);
    let utxos = wallet.clone().list_utxos().await.unwrap();
    assert_eq!(utxos.len(), 1);
    assert_eq!(utxos[0].txid, replacement);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_reorg_unconfirms_a_payment_until_it_is_mined_again() {
    fund_bitcoind().await;
    let dir = tempfile::tempdir().unwrap();
    let mnemonic = new_mnemonic();
    let wallet = open(&mnemonic, config(Vec::new()), electrum_url(), dir.path()).await;
    wallet.clone().sync().await.unwrap();
    let address = wallet.clone().new_address().await.unwrap();
    let txid = send(&address, 200_000).await;
    mine(1).await;
    let (_, transactions) = sync_until_listed(&wallet, "the confirmation", |balance, _| {
        balance.confirmed_sats == 200_000
    })
    .await;
    let old_block = transactions[0].confirmation_block_hash.clone().unwrap();
    let old_height = transactions[0].confirmation_height.unwrap();
    assert_eq!(
        old_block,
        rpc("getbestblockhash", json!([])).await.as_str().unwrap()
    );

    // Replace the tip by two empty blocks. All three calls go in one request: electrs
    // 0.10.2 hangs when it sees the chain get shorter, so it must not see the step between.
    let miner = rpc("getnewaddress", json!([])).await;
    rpc_batch(vec![
        ("invalidateblock", json!([old_block])),
        ("generateblock", json!([miner, []])),
        ("generateblock", json!([miner, []])),
    ])
    .await;
    assert_eq!(
        rpc("getblockcount", json!([])).await.as_u64().unwrap(),
        u64::from(old_height) + 1
    );
    assert_eq!(rpc("getrawmempool", json!([])).await, json!([txid]));

    // electrs can answer from the second-to-last block before it has the last one.
    let started = Instant::now();
    let (balance, transactions) = loop {
        let seen = sync_until_listed(&wallet, "the reorg", |balance, _| {
            balance.confirmed_sats == 0 && balance.untrusted_pending_sats == 200_000
        })
        .await;
        if wallet.clone().status().await.unwrap().tip_height == old_height + 1 {
            break seen;
        }
        assert!(
            started.elapsed() < WAIT,
            "timed out waiting for the new tip"
        );
    };
    assert_eq!(balance.total_sats, 200_000);
    assert_eq!(transactions.len(), 1);
    assert!(!transactions[0].is_confirmed);
    assert_eq!(transactions[0].confirmation_block_hash, None);
    let status = wallet.clone().status().await.unwrap();
    assert_eq!(status.tip_height, old_height + 1);
    assert_eq!(
        status.tip_hash,
        rpc("getbestblockhash", json!([])).await.as_str().unwrap()
    );

    // The reorged view is what the store holds.
    wallet.clone().stop().await.unwrap();
    let wallet = open(&mnemonic, config(Vec::new()), electrum_url(), dir.path()).await;
    assert_eq!(wallet.clone().balance().await.unwrap(), balance);
    assert_eq!(
        wallet.clone().status().await.unwrap().tip_hash,
        status.tip_hash
    );

    mine(1).await;
    let (balance, transactions) =
        sync_until_listed(&wallet, "the new confirmation", |balance, _| {
            balance.confirmed_sats == 200_000
        })
        .await;
    assert_eq!(balance.total_sats, 200_000);
    assert_eq!(transactions.len(), 1);
    assert_eq!(transactions[0].confirmation_height, Some(old_height + 2));
    assert_ne!(transactions[0].confirmation_block_hash, Some(old_block));
    wallet.clone().stop().await.unwrap();
    let wallet = open(&mnemonic, config(Vec::new()), electrum_url(), dir.path()).await;
    assert_eq!(
        wallet.clone().list_transactions().await.unwrap(),
        transactions
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_dead_servers_fail_in_bounded_time_and_the_wallet_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        dir.path(),
    )
    .await;
    let tip = wallet.clone().sync().await.unwrap().tip_height;

    // A server that accepts the connection and never answers.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            held.push(stream);
        }
    });
    wallet
        .clone()
        .set_electrum_server(format!("tcp://127.0.0.1:{port}"))
        .await
        .unwrap();
    let started = Instant::now();
    let error = wallet.clone().sync().await.unwrap_err();
    assert!(
        matches!(
            error,
            OnchainWalletError::Timeout | OnchainWalletError::Connection { .. }
        ),
        "{error:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(60));
    // The stored view is untouched and the real server works at once.
    assert_eq!(wallet.clone().status().await.unwrap().tip_height, tip);
    wallet
        .clone()
        .set_electrum_server(electrum_url())
        .await
        .unwrap();
    wallet.clone().sync().await.unwrap();
}

/// The README's "Moving a wallet from ldk-node", step by step, against a real server.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_the_readme_migration_steps_find_every_payment() {
    fund_bitcoind().await;
    let mnemonic = new_mnemonic();

    // The old wallet handed out addresses 0 to 30 and was paid at 0 and at 28, which is
    // more than a stop gap past 0.
    let old_dir = tempfile::tempdir().unwrap();
    let old = open(
        &mnemonic,
        config(Vec::new()),
        electrum_url(),
        old_dir.path(),
    )
    .await;
    old.clone().sync().await.unwrap();
    let mut shown = Vec::new();
    for _ in 0..=30 {
        shown.push(old.clone().new_address().await.unwrap());
    }
    send(&shown[0], 100_000).await;
    send(&shown[28], 200_000).await;
    mine(1).await;
    sync_until(&old, "the old wallet's payments", |b| {
        b.confirmed_sats == 300_000
    })
    .await;
    old.stop().await.unwrap();

    // A new store: open, reveal to the old wallet's last index, sync.
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(&mnemonic, config(Vec::new()), electrum_url(), dir.path()).await;
    wallet
        .clone()
        .reveal_receive_addresses_to(NativeSegwit, 30)
        .await
        .unwrap();
    let first = wallet.clone().sync().await.unwrap();
    assert_eq!(first.synced_accounts[0].kind, OnchainSyncKind::FullScan);
    let balance = wallet.clone().balance().await.unwrap();
    assert_eq!(
        (balance.total_sats, balance.confirmed_sats),
        (300_000, 300_000)
    );
    assert_eq!(wallet.clone().list_transactions().await.unwrap().len(), 2);
    // No address the old wallet showed is handed out again.
    let next = wallet.clone().new_address_info().await.unwrap();
    assert_eq!(next.index, 31);
    assert!(!shown.contains(&next.address));
    wallet.stop().await.unwrap();

    // The same with a full scan asked for by name.
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(&mnemonic, config(Vec::new()), electrum_url(), dir.path()).await;
    wallet
        .clone()
        .reveal_receive_addresses_to(NativeSegwit, 30)
        .await
        .unwrap();
    wallet.clone().full_scan(None).await.unwrap();
    assert_eq!(wallet.clone().balance().await.unwrap().total_sats, 300_000);
}

// ── Sending ─────────────────────────────────────────────────────────────

fn rate(sat_per_vb: u64) -> OnchainFeeRate {
    OnchainFeeRate {
        sat_per_kwu: sat_per_vb * 250,
    }
}

/// A call that may fail: the whole response, error included.
async fn rpc_try(method: &str, params: Value) -> Value {
    let url = std::env::var("ONCHAIN_WALLET_BITCOIND_RPC")
        .unwrap_or_else(|_| "http://127.0.0.1:43782".into());
    reqwest::Client::new()
        .post(url)
        .basic_auth("polaruser", Some("polarpass"))
        .json(&json!({ "jsonrpc": "1.0", "id": "onchain-wallet-test", "method": method, "params": params }))
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .expect("bitcoind RPC is not reachable")
        .json()
        .await
        .unwrap()
}

fn sats(btc: &Value) -> u64 {
    (btc.as_f64().unwrap() * 100_000_000.0).round() as u64
}

/// The node's mempool entry of `txid`, if it has one.
async fn mempool_entry(txid: &str) -> Option<Value> {
    let response = rpc_try("getmempoolentry", json!([txid])).await;
    response["error"]
        .is_null()
        .then(|| response["result"].clone())
}

async fn node_address() -> String {
    rpc("getnewaddress", json!([]))
        .await
        .as_str()
        .unwrap()
        .to_string()
}

/// What the node's wallet received at `address`, unconfirmed included.
async fn received_at(address: &str) -> u64 {
    sats(&rpc("getreceivedbyaddress", json!([address, 0])).await)
}

/// The inputs of a transaction the node knows.
async fn inputs_of(txid: &str) -> Vec<(String, u32)> {
    let tx = rpc("getrawtransaction", json!([txid, true])).await;
    tx["vin"]
        .as_array()
        .unwrap()
        .iter()
        .map(|input| {
            (
                input["txid"].as_str().unwrap().to_string(),
                input["vout"].as_u64().unwrap() as u32,
            )
        })
        .collect()
}

/// Pays the wallet one confirmed coin per entry and syncs until it has them.
async fn fund_confirmed(wallet: &Arc<OnchainWallet>, coins: &[(OnchainAddressType, u64)]) {
    fund_bitcoind().await;
    let before = wallet.clone().balance().await.unwrap().confirmed_sats;
    let mut total = 0;
    for (address_type, amount) in coins {
        let address = wallet
            .clone()
            .new_address_for_type(*address_type)
            .await
            .unwrap();
        send(&address, *amount).await;
        total += amount;
    }
    mine(1).await;
    sync_until(wallet, "funding", |b| b.confirmed_sats == before + total).await;
}

fn sent_txid(result: &OnchainSendResult) -> String {
    match result {
        OnchainSendResult::Accepted { txid, .. } => txid.clone(),
        other => panic!("not accepted: {other:?}"),
    }
}

fn resent_txid(result: &OnchainRebroadcastResult) -> String {
    match result {
        OnchainRebroadcastResult::Accepted { txid } => txid.clone(),
        other => panic!("not accepted: {other:?}"),
    }
}

async fn pending_rows(wallet: &Arc<OnchainWallet>) -> Vec<OnchainPendingBroadcast> {
    wallet.clone().list_pending_broadcasts().await.unwrap()
}

/// Syncs until the wallet's stored broadcasts satisfy `done`.
async fn sync_until_rows(
    wallet: &Arc<OnchainWallet>,
    what: &str,
    done: impl Fn(&[OnchainPendingBroadcast]) -> bool,
) {
    let started = Instant::now();
    loop {
        wallet.clone().sync().await.unwrap();
        // A second miss counts a minute after the first. The tests do not wait for it.
        wallet.age_misses_for_test(60);
        let rows = pending_rows(wallet).await;
        if done(&rows) {
            return;
        }
        assert!(
            started.elapsed() < WAIT,
            "timed out waiting for {what}: {rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Waits until the server has the node's last block. Fulcrum reads one up to half a second
/// late, and a sync before that says nothing about it.
async fn server_has_the_tip() {
    use electrum_client::ElectrumApi;
    let height = rpc("getblockcount", json!([])).await.as_u64().unwrap() as usize;
    tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        loop {
            let client = electrum_client::Client::new(&electrum_url()).unwrap();
            if client.block_headers_subscribe().unwrap().height >= height {
                return;
            }
            assert!(
                started.elapsed() < WAIT,
                "the server does not reach {height}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    })
    .await
    .unwrap();
}

/// Waits until the server lists `txid`, or no longer lists it, for every script it pays.
/// Fulcrum asks the node for its mempool every half second, so it lists a transaction later
/// than it accepts it. A test without the grace after a send would count that as a miss.
async fn server_lists(txid: &str, listed: bool) {
    use electrum_client::ElectrumApi;
    let tx: bitcoin::Transaction =
        bitcoin::consensus::encode::deserialize_hex(&raw_tx(txid).await).unwrap();
    let txid: bitcoin::Txid = txid.parse().unwrap();
    tokio::task::spawn_blocking(move || {
        let client = electrum_client::Client::new(&electrum_url()).unwrap();
        let started = Instant::now();
        while !tx.output.iter().all(|output| {
            let history = client.script_get_history(&output.script_pubkey).unwrap();
            history.iter().any(|entry| entry.tx_hash == txid) == listed
        }) {
            assert!(started.elapsed() < WAIT, "{txid} listed: not {listed}");
            std::thread::sleep(Duration::from_millis(100));
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_send_to_address_and_send_all() {
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        dir.path(),
    )
    .await;
    fund_confirmed(&wallet, &[(NativeSegwit, 200_000), (NativeSegwit, 90_000)]).await;

    let recipient = node_address().await;
    let result = wallet
        .clone()
        .send_to_address(recipient.clone(), 120_000, rate(3), None)
        .await
        .unwrap();
    let txid = sent_txid(&result);

    // The node took it: valid signatures, the amount, the fee and the replace-by-fee signal.
    let entry = mempool_entry(&txid).await.expect("not in the mempool");
    assert_eq!(received_at(&recipient).await, 120_000);
    let fee = sats(&entry["fees"]["base"]);
    let vsize = entry["vsize"].as_u64().unwrap();
    // The rate is per weight unit, the node's size is rounded up to whole vbytes.
    assert!(
        fee > 3 * (vsize - 1) && fee <= 3 * vsize + 3,
        "{fee} for {vsize}"
    );
    assert_eq!(entry["bip125-replaceable"], json!(true));
    let rows = pending_rows(&wallet).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].txid.as_str(), rows[0].fee_sats),
        (txid.as_str(), fee)
    );
    assert_eq!(rows[0].state, OnchainBroadcastState::Accepted);

    // Before any sync the wallet counts the payment, and its change is spendable.
    let balance = wallet.clone().balance().await.unwrap();
    assert_eq!(balance.total_sats, 290_000 - 120_000 - fee);
    assert_eq!(balance.spendable_sats, balance.total_sats);
    // A sync with the transaction in the mempool changes nothing.
    wallet.clone().sync().await.unwrap();
    assert_eq!(wallet.clone().balance().await.unwrap(), balance);

    mine(1).await;
    sync_until_rows(&wallet, "the send to confirm", |rows| rows.is_empty()).await;
    let confirmed = wallet.clone().balance().await.unwrap();
    assert_eq!(confirmed.confirmed_sats, 290_000 - 120_000 - fee);
    let listed = wallet.clone().list_transactions().await.unwrap();
    let sent = listed.iter().find(|tx| tx.txid == txid).unwrap();
    assert!(sent.is_confirmed);
    assert_eq!(sent.amount_sats, -((120_000 + fee) as i64));
    assert_eq!(sent.fee_sats, Some(fee));

    // Everything that is left, to one address.
    let everything = node_address().await;
    let quoted = wallet
        .clone()
        .calculate_send_all_fee(everything.clone(), rate(5), None)
        .await
        .unwrap();
    let result = wallet
        .clone()
        .send_all_to_address(everything.clone(), rate(5), None)
        .await
        .unwrap();
    let txid = sent_txid(&result);
    let entry = mempool_entry(&txid).await.expect("not in the mempool");
    assert_eq!(sats(&entry["fees"]["base"]), quoted);
    assert_eq!(
        received_at(&everything).await,
        confirmed.confirmed_sats - quoted
    );
    assert_eq!(
        wallet.clone().balance().await.unwrap(),
        OnchainWalletBalance::default()
    );
    mine(1).await;
    sync_until_rows(&wallet, "the send-all to confirm", |rows| rows.is_empty()).await;
    assert_eq!(
        wallet.clone().balance().await.unwrap(),
        OnchainWalletBalance::default()
    );
    wallet.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_chosen_outputs_and_spends_across_address_types() {
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(vec![Legacy, NestedSegwit, Taproot]),
        electrum_url(),
        dir.path(),
    )
    .await;
    fund_confirmed(
        &wallet,
        &[
            (Legacy, 110_000),
            (NestedSegwit, 120_000),
            (NativeSegwit, 130_000),
            (Taproot, 140_000),
            (Taproot, 150_000),
        ],
    )
    .await;
    let coins = wallet.clone().list_spendable_outputs().await.unwrap();
    assert_eq!(coins.len(), 5);
    let coin = |value: u64| coins.iter().find(|coin| coin.value_sats == value).unwrap();
    let chosen: Vec<OnchainOutPoint> = [110_000, 140_000]
        .iter()
        .map(|value| OnchainOutPoint {
            txid: coin(*value).txid.clone(),
            vout: coin(*value).vout,
        })
        .collect();

    // A legacy and a taproot coin, chosen by the caller, in one transaction.
    let recipient = node_address().await;
    let quoted = wallet
        .clone()
        .calculate_total_fee(recipient.clone(), 60_000, rate(2), Some(chosen.clone()))
        .await
        .unwrap();
    let result = wallet
        .clone()
        .send_to_address(recipient.clone(), 60_000, rate(2), Some(chosen.clone()))
        .await
        .unwrap();
    let txid = sent_txid(&result);
    let entry = mempool_entry(&txid).await.expect("not in the mempool");
    assert_eq!(sats(&entry["fees"]["base"]), quoted);
    let mut spent = inputs_of(&txid).await;
    spent.sort();
    let mut expected: Vec<(String, u32)> = chosen
        .iter()
        .map(|outpoint| (outpoint.txid.clone(), outpoint.vout))
        .collect();
    expected.sort();
    assert_eq!(spent, expected);
    assert_eq!(received_at(&recipient).await, 60_000);

    // The selection picks among the coins it is given.
    let selected = wallet
        .clone()
        .select_utxos_with_algorithm(
            200_000,
            rate(2),
            OnchainCoinSelectionAlgorithm::BranchAndBound,
            None,
        )
        .await
        .unwrap();
    assert!(selected.iter().map(|coin| coin.value_sats).sum::<u64>() > 200_000);

    // Every address type at once: the three untouched coins and the unconfirmed change.
    let everything = node_address().await;
    let before = wallet.clone().balance().await.unwrap();
    assert_eq!(before.total_sats, 650_000 - 60_000 - quoted);
    let result = wallet
        .clone()
        .send_all_to_address(everything.clone(), rate(4), None)
        .await
        .unwrap();
    let txid = sent_txid(&result);
    let entry = mempool_entry(&txid).await.expect("not in the mempool");
    assert_eq!(inputs_of(&txid).await.len(), 4);
    assert_eq!(
        received_at(&everything).await,
        before.total_sats - sats(&entry["fees"]["base"])
    );
    mine(1).await;
    sync_until_rows(&wallet, "both sends to confirm", |rows| rows.is_empty()).await;
    assert_eq!(
        wallet.clone().balance().await.unwrap(),
        OnchainWalletBalance::default()
    );
    wallet.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_fee_bump_replaces_the_payment() {
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        dir.path(),
    )
    .await;
    fund_confirmed(&wallet, &[(NativeSegwit, 200_000)]).await;

    let recipient = node_address().await;
    let original = sent_txid(
        &wallet
            .clone()
            .send_to_address(recipient.clone(), 80_000, rate(2), None)
            .await
            .unwrap(),
    );
    assert!(mempool_entry(&original).await.is_some());
    wallet.clone().sync().await.unwrap();

    // A bump the node's rules refuse is refused before it is built.
    let too_low = wallet
        .clone()
        .bump_fee_by_rbf(original.clone(), rate(2))
        .await;
    assert!(
        matches!(
            too_low,
            Err(OnchainWalletError::ReplacementFeeTooLow { .. })
        ),
        "{too_low:?}"
    );

    let replacement = sent_txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.clone(), rate(12))
            .await
            .unwrap(),
    );
    assert_ne!(replacement, original);
    assert!(mempool_entry(&original).await.is_none());
    let entry = mempool_entry(&replacement)
        .await
        .expect("not in the mempool");
    let fee = sats(&entry["fees"]["base"]);
    let vsize = entry["vsize"].as_u64().unwrap();
    assert!(
        fee > 12 * (vsize - 1) && fee <= 12 * vsize + 12,
        "{fee} for {vsize}"
    );
    assert_eq!(inputs_of(&replacement).await.len(), 1);
    assert_eq!(
        wallet.clone().balance().await.unwrap().total_sats,
        200_000 - 80_000 - fee
    );
    let rows = pending_rows(&wallet).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].kind, OnchainBroadcastKind::FeeBump);
    assert_eq!(rows[0].replaces_txid.as_deref(), Some(original.as_str()));

    // Syncs before and after the block agree with what the wallet already shows.
    let (balance, listed) = sync_until_listed(&wallet, "the replacement", |_, listed| {
        listed.iter().any(|tx| tx.txid == replacement)
    })
    .await;
    assert!(listed.iter().all(|tx| tx.txid != original));
    assert_eq!(balance.total_sats, 200_000 - 80_000 - fee);
    mine(1).await;
    sync_until_rows(&wallet, "the replacement to confirm", |rows| {
        rows.is_empty()
    })
    .await;
    // The recipient is paid once, the same amount. (Before the block the node's wallet
    // counts the replaced payment too.)
    assert_eq!(
        sats(&rpc("getreceivedbyaddress", json!([recipient, 1])).await),
        80_000
    );
    let listed = wallet.clone().list_transactions().await.unwrap();
    assert!(listed.iter().all(|tx| tx.txid != original));
    assert!(listed
        .iter()
        .any(|tx| tx.txid == replacement && tx.is_confirmed));
    assert_eq!(
        wallet.clone().balance().await.unwrap().confirmed_sats,
        200_000 - 80_000 - fee
    );
    let confirmed = wallet
        .clone()
        .bump_fee_by_rbf(replacement.clone(), rate(30))
        .await;
    assert_eq!(
        confirmed,
        Err(OnchainWalletError::TransactionAlreadyConfirmed)
    );
    wallet.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_child_pays_for_its_parent() {
    fund_bitcoind().await;
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        dir.path(),
    )
    .await;
    wallet.clone().sync().await.unwrap();

    // An incoming payment at 1 sat/vB.
    let address = wallet.clone().new_address().await.unwrap();
    let parent = rpc(
        "sendtoaddress",
        json!({ "address": address, "amount": "0.00300000", "fee_rate": 1 }),
    )
    .await
    .as_str()
    .unwrap()
    .to_string();
    sync_until(&wallet, "the incoming payment", |b| {
        b.untrusted_pending_sats == 300_000
    })
    .await;
    assert_eq!(wallet.clone().balance().await.unwrap().spendable_sats, 0);
    let parent_entry = mempool_entry(&parent).await.unwrap();

    // What the server estimates on a chain with no fee history, read from its real reply.
    let estimates = wallet
        .clone()
        .estimate_fee_rates(vec![2, 6, 144])
        .await
        .unwrap();
    assert_eq!(estimates.len(), 3);
    if estimates[0].fee_rate.is_none() {
        assert_eq!(
            wallet
                .clone()
                .accelerate_by_cpfp(parent.clone(), None, None)
                .await,
            Err(OnchainWalletError::FeeEstimateUnavailable)
        );
    }

    // A child that brings the two to 20 sat/vB together.
    let child_rate = wallet
        .clone()
        .calculate_cpfp_fee_rate_for_target(parent.clone(), rate(20), None)
        .await
        .unwrap();
    assert!(child_rate.sat_per_kwu > rate(20).sat_per_kwu);
    let child = sent_txid(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.clone(), Some(child_rate), None)
            .await
            .unwrap(),
    );
    let entry = mempool_entry(&child).await.expect("not in the mempool");
    assert_eq!(
        inputs_of(&child).await,
        vec![(parent.clone(), {
            let tx = rpc("getrawtransaction", json!([parent, true])).await;
            tx["vout"]
                .as_array()
                .unwrap()
                .iter()
                .find(|output| sats(&output["value"]) == 300_000)
                .unwrap()["n"]
                .as_u64()
                .unwrap() as u32
        })]
    );
    let package_fee = sats(&entry["fees"]["ancestor"]);
    let package_vsize = entry["ancestorsize"].as_u64().unwrap();
    assert_eq!(
        package_fee,
        sats(&parent_entry["fees"]["base"]) + sats(&entry["fees"]["base"])
    );
    assert!(
        // Each of the two sizes is rounded up to whole vbytes.
        package_fee > 20 * (package_vsize - 2) && package_fee <= 21 * package_vsize,
        "{package_fee} for {package_vsize}"
    );
    // The child pays the wallet itself, and falls with the incoming payment it spends: its
    // sender can still replace that.
    let child_fee = sats(&entry["fees"]["base"]);
    let balance = wallet.clone().balance().await.unwrap();
    assert_eq!(balance.total_sats, 300_000 - child_fee);
    assert_eq!(balance.untrusted_pending_sats, 300_000 - child_fee);
    assert_eq!(balance.trusted_pending_sats, 0);

    mine(1).await;
    sync_until(&wallet, "parent and child to confirm", |b| {
        b.confirmed_sats == 300_000 - child_fee
    })
    .await;
    assert!(pending_rows(&wallet).await.is_empty());
    assert_eq!(
        wallet
            .clone()
            .accelerate_by_cpfp(parent, Some(rate(30)), None)
            .await,
        Err(OnchainWalletError::TransactionAlreadyConfirmed)
    );
    wallet.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_rejected_broadcast_frees_its_coins() {
    // Two devices on one seed: the second builds on a coin the first has spent.
    let mnemonic = new_mnemonic();
    let first_dir = tempfile::tempdir().unwrap();
    let second_dir = tempfile::tempdir().unwrap();
    let first = open(
        &mnemonic,
        config(Vec::new()),
        electrum_url(),
        first_dir.path(),
    )
    .await;
    fund_confirmed(&first, &[(NativeSegwit, 200_000)]).await;
    let second = open(
        &mnemonic,
        config(Vec::new()),
        electrum_url(),
        second_dir.path(),
    )
    .await;
    sync_until(&second, "the second device", |b| {
        b.confirmed_sats == 200_000
    })
    .await;
    let before = second.clone().balance().await.unwrap();

    let winner = sent_txid(
        &first
            .clone()
            .send_to_address(node_address().await, 50_000, rate(5), None)
            .await
            .unwrap(),
    );

    // In the mempool: the node refuses a second spend that pays no more.
    let recipient = node_address().await;
    let refused = second
        .clone()
        .send_to_address(recipient.clone(), 70_000, rate(5), None)
        .await
        .unwrap();
    let OnchainSendResult::Rejected { txid, reason } = &refused else {
        panic!("not rejected: {refused:?}");
    };
    assert!(
        matches!(
            reason,
            OnchainBroadcastRejection::FeeTooLow | OnchainBroadcastRejection::Conflict
        ),
        "{reason:?}"
    );
    assert!(mempool_entry(txid).await.is_none());
    assert!(mempool_entry(&winner).await.is_some());
    assert_eq!(second.clone().balance().await.unwrap(), before);
    assert_eq!(second.clone().list_transactions().await.unwrap().len(), 1);
    assert!(pending_rows(&second).await.is_empty());
    assert_eq!(
        second.clone().list_spendable_outputs().await.unwrap().len(),
        1
    );

    // In a block: the coin is gone.
    mine(1).await;
    sync_until_rows(&first, "the first send to confirm", |rows| rows.is_empty()).await;
    let refused = second
        .clone()
        .send_to_address(recipient.clone(), 70_000, rate(5), None)
        .await
        .unwrap();
    let OnchainSendResult::Rejected { reason, .. } = &refused else {
        panic!("not rejected: {refused:?}");
    };
    assert_eq!(*reason, OnchainBroadcastRejection::MissingInputs);
    assert_eq!(second.clone().balance().await.unwrap(), before);
    assert!(pending_rows(&second).await.is_empty());
    assert_eq!(received_at(&recipient).await, 0);

    // A sync shows the second device what happened, and it pays from the change.
    let expected = first.clone().balance().await.unwrap();
    sync_until(&second, "the second device to catch up", |b| *b == expected).await;
    let result = second
        .clone()
        .send_to_address(recipient.clone(), 70_000, rate(5), None)
        .await
        .unwrap();
    assert!(mempool_entry(&sent_txid(&result)).await.is_some());
    assert_eq!(received_at(&recipient).await, 70_000);
    // Other tests expect an empty mempool.
    mine(1).await;
    first.stop().await.unwrap();
    second.stop().await.unwrap();
}

/// What the relay below does with broadcast requests. The setting holds until it is
/// changed, so a client that sent a request again would meet it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cut {
    Never,
    /// Closes the connection without passing the request on.
    BeforeTheServer,
    /// Passes the request on, waits for the server's answer and closes without giving it.
    AfterTheServer,
    /// Passes the first request on and loses its answer, and answers any later one itself
    /// the way a second backend that never saw the inputs would.
    AfterTheServerThenAnotherBackend,
    /// Answers as that second backend.
    AnotherBackend,
}

/// A relay between the wallet and electrs that can lose a broadcast or its answer.
struct Relay {
    url: String,
    cut: Arc<std::sync::Mutex<Cut>>,
    /// The broadcast requests the relay read.
    broadcasts: Arc<std::sync::atomic::AtomicUsize>,
    /// The raw transaction of the last broadcast request, as hex.
    last_broadcast: Arc<std::sync::Mutex<Option<String>>>,
    /// Txids the relay takes out of every history the server sends: a server whose
    /// mempool lost the transactions while other nodes keep them.
    hidden: Arc<std::sync::Mutex<Vec<String>>>,
}

/// `line` without the history entries of `txid`.
fn without_tx(line: &str, txid: &str) -> String {
    let Ok(mut reply) = serde_json::from_str::<Value>(line) else {
        return line.to_string();
    };
    if let Some(entries) = reply["result"].as_array_mut() {
        entries.retain(|entry| entry["tx_hash"].as_str() != Some(txid));
    }
    reply.to_string()
}

async fn start_relay() -> Relay {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    let upstream = electrum_url().trim_start_matches("tcp://").to_string();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("tcp://{}", listener.local_addr().unwrap());
    let cut = Arc::new(std::sync::Mutex::new(Cut::Never));
    let shared = Arc::clone(&cut);
    let broadcasts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::clone(&broadcasts);
    let last_broadcast = Arc::new(std::sync::Mutex::new(None));
    let last = Arc::clone(&last_broadcast);
    let hidden = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let hide = Arc::clone(&hidden);
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                return;
            };
            let upstream = upstream.clone();
            let cut = Arc::clone(&shared);
            let seen = Arc::clone(&seen);
            let last = Arc::clone(&last);
            let hide = Arc::clone(&hide);
            tokio::spawn(async move {
                let Ok(server) = TcpStream::connect(&upstream).await else {
                    return;
                };
                let (client_read, mut client_write) = client.into_split();
                let (server_read, mut server_write) = server.into_split();
                let mut from_client = BufReader::new(client_read).lines();
                let mut from_server = BufReader::new(server_read).lines();
                loop {
                    tokio::select! {
                        line = from_client.next_line() => {
                            let Ok(Some(line)) = line else { return };
                            let mode = if line.contains("blockchain.transaction.broadcast") {
                                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                if let Ok(request) = serde_json::from_str::<Value>(&line) {
                                    *last.lock().unwrap() =
                                        request["params"][0].as_str().map(str::to_string);
                                }
                                let mut cut = cut.lock().unwrap();
                                let mode = *cut;
                                if mode == Cut::AfterTheServerThenAnotherBackend {
                                    *cut = Cut::AnotherBackend;
                                }
                                mode
                            } else {
                                Cut::Never
                            };
                            if mode == Cut::BeforeTheServer {
                                return;
                            }
                            if mode == Cut::AnotherBackend {
                                let id = serde_json::from_str::<Value>(&line).unwrap()["id"].clone();
                                let reply = json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": {
                                        "code": 1,
                                        "message": "sendrawtransaction RPC error: \
                                                    {\"code\":-25,\"message\":\"bad-txns-inputs-missingorspent\"}",
                                    },
                                });
                                if client_write.write_all(format!("{reply}\n").as_bytes()).await.is_err() {
                                    return;
                                }
                                continue;
                            }
                            if server_write.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                                return;
                            }
                            if mode != Cut::Never {
                                let _ = from_server.next_line().await;
                                return;
                            }
                        }
                        line = from_server.next_line() => {
                            let Ok(Some(line)) = line else { return };
                            let hidden = hide.lock().unwrap().clone();
                            let line = hidden.iter().fold(line, |line, txid| {
                                if line.contains(txid) {
                                    without_tx(&line, txid)
                                } else {
                                    line
                                }
                            });
                            if client_write.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    Relay {
        url,
        cut,
        broadcasts,
        last_broadcast,
        hidden,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_an_unknown_outcome_is_settled_by_a_sync_both_ways() {
    let relay = start_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let mnemonic = new_mnemonic();
    let wallet = open(&mnemonic, config(Vec::new()), relay.url.clone(), dir.path()).await;
    fund_confirmed(&wallet, &[(NativeSegwit, 20_000)]).await;
    let funded = wallet.clone().balance().await.unwrap();

    // The answer is lost, the transaction arrived.
    let recipient = node_address().await;
    *relay.cut.lock().unwrap() = Cut::AfterTheServer;
    let result = wallet
        .clone()
        .send_to_address(recipient.clone(), 4_000, rate(3), None)
        .await
        .unwrap();
    *relay.cut.lock().unwrap() = Cut::Never;
    let OnchainSendResult::Unknown { txid: arrived, .. } = &result else {
        panic!("not unknown: {result:?}");
    };
    assert!(mempool_entry(arrived).await.is_some());
    let rows = pending_rows(&wallet).await;
    assert_eq!(rows[0].state, OnchainBroadcastState::Unknown);
    let fee = rows[0].fee_sats;
    // The wallet counts it meanwhile: its coin is not offered again.
    let counted = wallet.clone().balance().await.unwrap();
    assert_eq!(counted.total_sats, 20_000 - 4_000 - fee);
    sync_until_rows(&wallet, "the server to list the send", |rows| {
        rows.len() == 1 && rows[0].state == OnchainBroadcastState::Accepted
    })
    .await;
    assert_eq!(wallet.clone().balance().await.unwrap(), counted);
    mine(1).await;
    sync_until_rows(&wallet, "the send to confirm", |rows| rows.is_empty()).await;
    assert_eq!(
        wallet.clone().balance().await.unwrap().confirmed_sats,
        20_000 - 4_000 - fee
    );
    assert_eq!(received_at(&recipient).await, 4_000);
    let settled = wallet.clone().balance().await.unwrap();

    // The request is lost, the transaction never arrived.
    let recipient = node_address().await;
    *relay.cut.lock().unwrap() = Cut::BeforeTheServer;
    let result = wallet
        .clone()
        .send_to_address(recipient.clone(), 3_000, rate(3), None)
        .await
        .unwrap();
    *relay.cut.lock().unwrap() = Cut::Never;
    let OnchainSendResult::Unknown { txid: lost, .. } = &result else {
        panic!("not unknown: {result:?}");
    };
    assert!(mempool_entry(lost).await.is_none());
    let counted = wallet.clone().balance().await.unwrap();
    assert!(counted.total_sats < settled.total_sats - 3_000);
    // Right after the attempt a sync keeps it: the server may only be behind.
    wallet.clone().sync().await.unwrap();
    assert_eq!(pending_rows(&wallet).await.len(), 1);
    assert_eq!(wallet.clone().balance().await.unwrap(), counted);
    // Past the wait one sync that misses it still drops nothing: the server may have been
    // restarted a moment ago.
    wallet.set_eviction_grace_for_test(0);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        pending_rows(&wallet).await[0].state,
        OnchainBroadcastState::Unknown
    );
    assert_eq!(wallet.clone().balance().await.unwrap(), counted);
    // Another right after it drops nothing either.
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        pending_rows(&wallet).await[0].state,
        OnchainBroadcastState::Unknown
    );
    // A minute later the second miss drops it, on the server's word that it has no such
    // transaction. Its entry stays for a retry.
    wallet.age_misses_for_test(60);
    wallet.clone().sync().await.unwrap();
    let rows = pending_rows(&wallet).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, OnchainBroadcastState::Dropped);
    assert_eq!(wallet.clone().balance().await.unwrap(), settled);
    assert!(wallet
        .clone()
        .list_transactions()
        .await
        .unwrap()
        .iter()
        .all(|tx| tx.txid != *lost));
    assert_eq!(received_at(&recipient).await, 0);
    // It stays dropped over a restart, until the app dismisses it.
    wallet.clone().stop().await.unwrap();
    let wallet = open(&mnemonic, config(Vec::new()), relay.url.clone(), dir.path()).await;
    assert_eq!(wallet.clone().balance().await.unwrap(), settled);
    assert_eq!(
        pending_rows(&wallet).await[0].state,
        OnchainBroadcastState::Dropped
    );
    wallet
        .clone()
        .dismiss_dropped_broadcast(lost.clone())
        .await
        .unwrap();
    assert!(pending_rows(&wallet).await.is_empty());

    // Paid again, at the rate the wallet names: a node may still hold the dismissed one,
    // so the new one pays more than it. Lost again, and sent again by hand.
    *relay.cut.lock().unwrap() = Cut::BeforeTheServer;
    let result = at_the_rate_named(rate(3), |rate| {
        wallet
            .clone()
            .send_to_address(recipient.clone(), 3_000, rate, None)
    })
    .await
    .unwrap();
    *relay.cut.lock().unwrap() = Cut::Never;
    let OnchainSendResult::Unknown { txid: retried, .. } = &result else {
        panic!("not unknown: {result:?}");
    };
    assert!(mempool_entry(retried).await.is_none());
    let again = wallet
        .clone()
        .rebroadcast_transaction(retried.clone())
        .await
        .unwrap();
    assert_eq!(resent_txid(&again), *retried);
    assert!(mempool_entry(retried).await.is_some());
    assert_eq!(received_at(&recipient).await, 3_000);
    // Sent a third time, the server's "already have it" is a success too.
    let known = wallet
        .clone()
        .rebroadcast_transaction(retried.clone())
        .await
        .unwrap();
    assert_eq!(resent_txid(&known), *retried);
    mine(1).await;
    sync_until_rows(&wallet, "the resent payment to confirm", |rows| {
        rows.is_empty()
    })
    .await;
    assert_eq!(funded.confirmed_sats, 20_000);
    give_back(&wallet).await;
    wallet.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_lost_answer_is_one_attempt_and_a_later_refusal_frees_nothing() {
    use std::sync::atomic::Ordering;

    let relay = start_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let mnemonic = new_mnemonic();
    let wallet = open(&mnemonic, config(Vec::new()), relay.url.clone(), dir.path()).await;
    fund_confirmed(&wallet, &[(NativeSegwit, 200_000), (NativeSegwit, 200_000)]).await;
    let recipient = node_address().await;

    // The node takes the payment and the answer is lost. A client that sent the request
    // again would reach a backend that refuses it for spent inputs.
    *relay.cut.lock().unwrap() = Cut::AfterTheServerThenAnotherBackend;
    let result = wallet
        .clone()
        .send_to_address(recipient.clone(), 50_000, rate(5), None)
        .await
        .unwrap();
    let OnchainSendResult::Unknown { txid, fee_sats } = &result else {
        panic!("not unknown: {result:?}");
    };
    assert_eq!(relay.broadcasts.load(Ordering::SeqCst), 1);
    assert!(mempool_entry(txid).await.is_some());
    assert_eq!(received_at(&recipient).await, 50_000);
    let counted = wallet.clone().balance().await.unwrap();
    assert_eq!(counted.total_sats, 400_000 - 50_000 - fee_sats);
    let spent = inputs_of(txid).await;
    let free = |coins: Vec<OnchainWalletUtxo>| {
        coins
            .iter()
            .any(|coin| spent.contains(&(coin.txid.clone(), coin.vout)))
    };
    assert!(!free(
        wallet.clone().list_spendable_outputs().await.unwrap()
    ));

    // The app sends it again and gets the other backend's refusal. The payment's coins
    // stay spent, so nothing the user does next can pay the recipient twice from them.
    let refused = wallet
        .clone()
        .rebroadcast_transaction(txid.clone())
        .await
        .unwrap();
    assert_eq!(
        refused,
        OnchainRebroadcastResult::Refused {
            txid: txid.clone(),
            reason: OnchainBroadcastRejection::MissingInputs,
        }
    );
    assert_eq!(relay.broadcasts.load(Ordering::SeqCst), 2);
    *relay.cut.lock().unwrap() = Cut::Never;
    assert_eq!(wallet.clone().balance().await.unwrap(), counted);
    assert!(!free(
        wallet.clone().list_spendable_outputs().await.unwrap()
    ));
    let rows = pending_rows(&wallet).await;
    assert_eq!(
        (rows.len(), rows[0].state, rows[0].attempts),
        (1, OnchainBroadcastState::Unknown, 2)
    );

    sync_until_rows(&wallet, "the server to list the send", |rows| {
        rows.len() == 1 && rows[0].state == OnchainBroadcastState::Accepted
    })
    .await;
    mine(1).await;
    sync_until_rows(&wallet, "the send to confirm", |rows| rows.is_empty()).await;
    assert_eq!(received_at(&recipient).await, 50_000);
    wallet.stop().await.unwrap();
}

/// electrs answers a lookup by txid for a transaction that left its mempool, from a cache.
/// The wallet asks for a script's history instead, so a replaced payment is settled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_payment_replaced_from_a_second_device_is_dropped_on_the_first() {
    fund_bitcoind().await;
    let mnemonic = new_mnemonic();
    let dir_one = tempfile::tempdir().unwrap();
    let dir_two = tempfile::tempdir().unwrap();
    let one = open(&mnemonic, config(vec![]), electrum_url(), dir_one.path()).await;
    let two = open(&mnemonic, config(vec![]), electrum_url(), dir_two.path()).await;
    fund_confirmed(&one, &[(NativeSegwit, 200_000), (NativeSegwit, 150_000)]).await;
    sync_until(&two, "second device funding", |b| {
        b.confirmed_sats == 350_000
    })
    .await;
    one.set_eviction_grace_for_test(0);

    let payee = node_address().await;
    let original = sent_txid(
        &one.clone()
            .send_to_address(payee.clone(), 50_000, rate(2), None)
            .await
            .unwrap(),
    );
    sync_until_listed(&two, "the payment on the second device", |_, txs| {
        txs.iter().any(|tx| tx.txid == original)
    })
    .await;
    let bump = sent_txid(
        &two.clone()
            .bump_fee_by_rbf(original.clone(), rate(12))
            .await
            .unwrap(),
    );
    assert!(mempool_entry(&bump).await.is_some());
    assert!(mempool_entry(&original).await.is_none());

    sync_until_rows(&one, "the replaced payment to be dropped", |rows| {
        rows.len() == 1 && rows[0].state == OnchainBroadcastState::Dropped
    })
    .await;
    let listed: Vec<String> = one
        .clone()
        .list_transactions()
        .await
        .unwrap()
        .into_iter()
        .map(|tx| tx.txid)
        .collect();
    assert!(listed.contains(&bump) && !listed.contains(&original));
    // The replacement pays the recipient, so neither retry is offered a way to pay twice.
    assert_eq!(
        one.clone().rebroadcast_transaction(original.clone()).await,
        Err(OnchainWalletError::InputsAlreadySpent)
    );
    assert_eq!(
        one.clone()
            .bump_fee_by_rbf(original.clone(), rate(30))
            .await,
        Err(OnchainWalletError::InputsAlreadySpent)
    );
    mine(1).await;
    sync_until_rows(&one, "rows settle", |rows| rows.is_empty()).await;
    assert_eq!(received_at(&payee).await, 50_000);
    one.stop().await.unwrap();
    two.stop().await.unwrap();
}

/// The sender of an incoming payment replaces it after the wallet sped it up with a child.
/// electrs keeps answering for the child by its txid; its histories do not list it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_the_child_of_a_cancelled_incoming_payment_leaves_the_balance() {
    fund_bitcoind().await;
    let mnemonic = new_mnemonic();
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(&mnemonic, config(vec![]), electrum_url(), dir.path()).await;
    wallet.clone().sync().await.unwrap();
    wallet.set_eviction_grace_for_test(0);
    let address = wallet.clone().new_address().await.unwrap();
    // Replaceable, at 1 sat/vB.
    let payment = rpc(
        "sendtoaddress",
        json!([
            address,
            "0.00100000",
            "",
            "",
            false,
            true,
            null,
            "unset",
            null,
            1
        ]),
    )
    .await
    .as_str()
    .unwrap()
    .to_string();
    sync_until(&wallet, "the incoming payment", |b| {
        b.untrusted_pending_sats == 100_000
    })
    .await;
    let child = sent_txid(
        &wallet
            .clone()
            .accelerate_by_cpfp(payment.clone(), Some(rate(5)), None)
            .await
            .unwrap(),
    );
    server_lists(&child, true).await;
    sync_until_rows(&wallet, "the child at the server", |rows| {
        rows.iter()
            .any(|row| row.state == OnchainBroadcastState::Accepted)
    })
    .await;
    assert!(mempool_entry(&child).await.is_some());

    // The sender spends the payment's inputs back to itself, at a fee that replaces both.
    let mut total = 0u64;
    let mut spends = Vec::new();
    for (txid, vout) in inputs_of(&payment).await {
        let previous = rpc("getrawtransaction", json!([txid, true])).await;
        total += sats(&previous["vout"][vout as usize]["value"]);
        spends.push(json!({ "txid": txid, "vout": vout, "sequence": 0xffff_fffdu32 }));
    }
    let back = node_address().await;
    let amount = total - 60_000;
    let btc = format!("{}.{:08}", amount / 100_000_000, amount % 100_000_000);
    let raw = rpc("createrawtransaction", json!([spends, [{ back: btc }]])).await;
    let signed = rpc("signrawtransactionwithwallet", json!([raw])).await;
    rpc("sendrawtransaction", json!([signed["hex"], 0])).await;
    assert!(mempool_entry(&payment).await.is_none());
    assert!(mempool_entry(&child).await.is_none());

    sync_until_rows(&wallet, "the child to be dropped", |rows| {
        rows.len() == 1 && rows[0].state == OnchainBroadcastState::Dropped
    })
    .await;
    let balance = wallet.clone().balance().await.unwrap();
    assert_eq!(balance.total_sats, 0, "{balance:?}");
    let listed: Vec<String> = wallet
        .clone()
        .list_transactions()
        .await
        .unwrap()
        .into_iter()
        .map(|tx| tx.txid)
        .collect();
    assert!(!listed.contains(&payment) && !listed.contains(&child));
    // The child cannot come back without its parent.
    assert!(wallet
        .clone()
        .rebroadcast_transaction(child.clone())
        .await
        .is_err());
    mine(1).await;
    wallet.clone().sync().await.unwrap();
    assert_eq!(wallet.clone().balance().await.unwrap().total_sats, 0);
    wallet.stop().await.unwrap();
}

/// What the node's mempool entry says `txid` pays per 1000 weight units, rounded down.
async fn mempool_rate(txid: &str) -> u64 {
    let entry = mempool_entry(txid).await.expect("not in the mempool");
    sats(&entry["fees"]["base"]) * 1000 / entry["weight"].as_u64().unwrap()
}

async fn outputs_of(txid: &str) -> usize {
    let tx = rpc("getrawtransaction", json!([txid, true])).await;
    tx["vout"].as_array().unwrap().len()
}

/// Every shape a fee bump and a child take, each one accepted by bitcoind's mempool in
/// place of what it replaces.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_every_shape_of_fee_bump_is_accepted_by_the_node() {
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(vec![Taproot]),
        electrum_url(),
        dir.path(),
    )
    .await;
    fund_confirmed(
        &wallet,
        &[
            (NativeSegwit, 200_000),
            (NativeSegwit, 60_000),
            (NativeSegwit, 50_000),
            (Taproot, 40_000),
            // One confirmed coin for each of the two bumps that have to add one.
            (NativeSegwit, 150_000),
            (NativeSegwit, 120_000),
        ],
    )
    .await;
    let coins = wallet.clone().list_spendable_outputs().await.unwrap();
    let coin = |sats: u64| -> Vec<OnchainOutPoint> {
        coins
            .iter()
            .filter(|coin| coin.value_sats == sats)
            .map(|coin| OnchainOutPoint {
                txid: coin.txid.clone(),
                vout: coin.vout,
            })
            .collect()
    };
    let payee = node_address().await;

    // The fee comes out of the change.
    let original = sent_txid(
        &wallet
            .clone()
            .send_to_address(payee.clone(), 80_000, rate(2), Some(coin(200_000)))
            .await
            .unwrap(),
    );
    let bump = sent_txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.clone(), rate(10))
            .await
            .unwrap(),
    );
    assert!(mempool_entry(&original).await.is_none());
    assert!(mempool_rate(&bump).await >= rate(10).sat_per_kwu);
    assert_eq!(
        (inputs_of(&bump).await.len(), outputs_of(&bump).await),
        (1, 2)
    );

    // The higher fee takes the change below the dust limit: the bump has no change.
    let original = sent_txid(
        &wallet
            .clone()
            .send_to_address(payee.clone(), 59_000, rate(2), Some(coin(60_000)))
            .await
            .unwrap(),
    );
    assert_eq!(outputs_of(&original).await, 2);
    let bump = sent_txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.clone(), rate(6))
            .await
            .unwrap(),
    );
    assert!(mempool_entry(&original).await.is_none());
    assert!(mempool_rate(&bump).await >= rate(6).sat_per_kwu);
    assert_eq!(
        (inputs_of(&bump).await.len(), outputs_of(&bump).await),
        (1, 1)
    );

    // No change to take the fee from: the bump adds a confirmed coin and makes change.
    let original = sent_txid(
        &wallet
            .clone()
            .send_to_address(payee.clone(), 49_700, rate(2), Some(coin(50_000)))
            .await
            .unwrap(),
    );
    assert_eq!(outputs_of(&original).await, 1);
    let bump = sent_txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.clone(), rate(10))
            .await
            .unwrap(),
    );
    assert!(mempool_entry(&original).await.is_none());
    assert!(mempool_rate(&bump).await >= rate(10).sat_per_kwu);
    assert_eq!(
        (inputs_of(&bump).await.len(), outputs_of(&bump).await),
        (2, 2)
    );

    // A send of everything from one coin, of another address type: the bump adds a coin
    // and pays the recipient what the original did.
    let original = sent_txid(
        &wallet
            .clone()
            .send_all_to_address(payee.clone(), rate(2), Some(coin(40_000)))
            .await
            .unwrap(),
    );
    let paid = sats(&rpc("getrawtransaction", json!([original, true])).await["vout"][0]["value"]);
    let bump = sent_txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.clone(), rate(10))
            .await
            .unwrap(),
    );
    assert!(mempool_entry(&original).await.is_none());
    assert!(mempool_rate(&bump).await >= rate(10).sat_per_kwu);
    let bump_tx = rpc("getrawtransaction", json!([bump, true])).await;
    assert!(bump_tx["vout"]
        .as_array()
        .unwrap()
        .iter()
        .any(|output| sats(&output["value"]) == paid));

    // A child of an incoming payment, to a change address and then replaced, and a child
    // to an address of someone else.
    for destination in [None, Some(node_address().await)] {
        let address = wallet.clone().new_address().await.unwrap();
        let parent = rpc(
            "sendtoaddress",
            json!({ "address": address, "amount": "0.00300000", "fee_rate": 1 }),
        )
        .await
        .as_str()
        .unwrap()
        .to_string();
        sync_until_listed(&wallet, "the incoming payment", |_, listed| {
            listed.iter().any(|tx| tx.txid == parent)
        })
        .await;
        let child = sent_txid(
            &wallet
                .clone()
                .accelerate_by_cpfp(parent.clone(), Some(rate(8)), destination.clone())
                .await
                .unwrap(),
        );
        assert!(mempool_rate(&child).await >= rate(8).sat_per_kwu);
        assert_eq!(inputs_of(&child).await[0].0, parent);
        if destination.is_none() {
            let bump = sent_txid(
                &wallet
                    .clone()
                    .bump_fee_by_rbf(child.clone(), rate(20))
                    .await
                    .unwrap(),
            );
            assert!(mempool_entry(&child).await.is_none());
            assert!(mempool_rate(&bump).await >= rate(20).sat_per_kwu);
            assert_eq!(inputs_of(&bump).await[0].0, parent);
        }
    }

    mine(1).await;
    sync_until_rows(&wallet, "everything to confirm", |rows| rows.is_empty()).await;
    wallet.stop().await.unwrap();
}

/// A parent at 1 sat/vB below a grandparent at 50. The node's miner takes the grandparent
/// for its own fee, so the child has to bring the parent and itself to the target.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_child_lifts_its_parent_below_a_well_paid_grandparent() {
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        dir.path(),
    )
    .await;
    fund_confirmed(&wallet, &[(NativeSegwit, 500_000)]).await;
    let payee = node_address().await;
    let grandparent = sent_txid(
        &wallet
            .clone()
            .send_to_address(payee.clone(), 20_000, rate(50), None)
            .await
            .unwrap(),
    );
    let parent = sent_txid(
        &wallet
            .clone()
            .send_to_address(payee.clone(), 10_000, rate(1), None)
            .await
            .unwrap(),
    );
    assert_eq!(inputs_of(&parent).await[0].0, grandparent);
    let child_rate = wallet
        .clone()
        .calculate_cpfp_fee_rate_for_target(parent.clone(), rate(20), None)
        .await
        .unwrap();
    let child = sent_txid(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.clone(), Some(child_rate), None)
            .await
            .unwrap(),
    );
    // The node's own sums over the child and all it descends from, less the grandparent.
    let top = mempool_entry(&grandparent).await.unwrap();
    let entry = mempool_entry(&child).await.unwrap();
    assert_eq!(entry["ancestorcount"].as_u64(), Some(3));
    let fee = sats(&entry["fees"]["ancestor"]) - sats(&top["fees"]["base"]);
    let weight = entry["weight"].as_u64().unwrap()
        + mempool_entry(&parent).await.unwrap()["weight"]
            .as_u64()
            .unwrap();
    let target = rate(20).sat_per_kwu;
    assert!(
        fee * 1000 >= target * weight && fee * 1000 <= (target + 100) * weight,
        "{fee} sats for {weight} weight units"
    );
    mine(1).await;
    sync_until_rows(&wallet, "the three to confirm", |rows| rows.is_empty()).await;
    wallet.stop().await.unwrap();
}

// ── Review round 3: one payment, paid once ──────────────────────────────

async fn raw_tx(txid: &str) -> String {
    rpc("getrawtransaction", json!([txid]))
        .await
        .as_str()
        .unwrap()
        .to_string()
}

/// Hands a raw transaction to the node as another node would relay it. `None` when the
/// node took it, else its refusal.
async fn relay_to_node(hex: &str) -> Option<String> {
    let response = rpc_try("sendrawtransaction", json!([hex])).await;
    (!response["error"].is_null()).then(|| response["error"]["message"].to_string())
}

async fn spends_a_coin_of(txid: &str, coins: &[(String, u32)]) -> bool {
    inputs_of(txid)
        .await
        .iter()
        .any(|input| coins.contains(input))
}

async fn syncs(wallet: &Arc<OnchainWallet>, count: usize) {
    for _ in 0..count {
        wallet.clone().sync().await.unwrap();
        wallet.age_misses_for_test(60);
    }
}

fn unknown_txid(result: &OnchainSendResult) -> String {
    match result {
        OnchainSendResult::Unknown { txid, .. } => txid.clone(),
        other => panic!("not unknown: {other:?}"),
    }
}

/// A-H1 of review round 3. A payment the server never got is dropped; its follow-up is
/// lost on the way too. Until the follow-up is settled no other send to the address goes
/// out, and the one that then does shares a coin with both, so a node that kept either
/// cannot confirm it beside the new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_follow_up_with_no_outcome_does_not_free_the_address_of_a_dropped_payment() {
    let relay = start_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        relay.url.clone(),
        dir.path(),
    )
    .await;
    fund_confirmed(&wallet, &[(NativeSegwit, 20_000), (NativeSegwit, 15_000)]).await;
    wallet.set_eviction_grace_for_test(0);
    let recipient = node_address().await;

    // The payment never reaches the server. Two syncs that miss it drop it.
    *relay.cut.lock().unwrap() = Cut::BeforeTheServer;
    let lost = unknown_txid(
        &wallet
            .clone()
            .send_to_address(recipient.clone(), 4_000, rate(3), None)
            .await
            .unwrap(),
    );
    let lost_hex = relay.last_broadcast.lock().unwrap().clone().unwrap();
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        pending_rows(&wallet).await[0].state,
        OnchainBroadcastState::Unknown,
        "one sync drops nothing"
    );
    wallet.age_misses_for_test(60);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        pending_rows(&wallet).await[0].state,
        OnchainBroadcastState::Dropped
    );

    // The follow-up is lost as well: its outcome is not known.
    let follow_up = unknown_txid(
        &at_the_rate_named(rate(3), |rate| {
            wallet
                .clone()
                .send_to_address(recipient.clone(), 3_000, rate, None)
        })
        .await
        .unwrap(),
    );
    let follow_up_hex = relay.last_broadcast.lock().unwrap().clone().unwrap();
    *relay.cut.lock().unwrap() = Cut::Never;
    let broadcasts = relay.broadcasts.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        wallet
            .clone()
            .send_to_address(recipient.clone(), 2_000, rate(3), None)
            .await,
        Err(OnchainWalletError::UnsettledBroadcastPaysAddress {
            txid: follow_up.clone()
        })
    );
    assert_eq!(
        relay.broadcasts.load(std::sync::atomic::Ordering::SeqCst),
        broadcasts
    );

    // Settled as dropped, it no longer blocks: the next send takes a coin of both.
    syncs(&wallet, 2).await;
    let third = sent_txid(
        &at_the_rate_named(rate(3), |rate| {
            wallet
                .clone()
                .send_to_address(recipient.clone(), 2_000, rate, None)
        })
        .await
        .unwrap(),
    );
    assert!(mempool_entry(&third).await.is_some());
    assert_eq!(pending_rows(&wallet).await.len(), 1);

    // Nodes that kept the first two hand them to this one. Neither gets in beside the
    // third: they spend its coin and pay less.
    for hex in [&lost_hex, &follow_up_hex] {
        let refusal = relay_to_node(hex).await;
        assert!(refusal.is_some(), "a rival of the payment was taken");
    }
    assert!(mempool_entry(&lost).await.is_none() && mempool_entry(&follow_up).await.is_none());
    mine(1).await;
    sync_until_rows(&wallet, "the payment to confirm", |rows| rows.is_empty()).await;
    // The recipient was paid once.
    assert_eq!(received_at(&recipient).await, 2_000);
    give_back(&wallet).await;
    wallet.stop().await.unwrap();
}

/// A-M1 of review round 3. Sending a lost fee bump again would replace the original,
/// and with it a payment made from the original's change. The bump leaves the list
/// when the server shows the original and not the bump, and is not sent again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_dropped_fee_bump_is_not_sent_again_over_a_later_payment() {
    let relay = start_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        relay.url.clone(),
        dir.path(),
    )
    .await;
    fund_confirmed(&wallet, &[(NativeSegwit, 200_000)]).await;
    wallet.set_eviction_grace_for_test(0);
    let recipient = node_address().await;
    let original = sent_txid(
        &wallet
            .clone()
            .send_to_address(recipient.clone(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );
    // The bump never reaches the server.
    *relay.cut.lock().unwrap() = Cut::BeforeTheServer;
    let bump = unknown_txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.clone(), rate(10))
            .await
            .unwrap(),
    );
    *relay.cut.lock().unwrap() = Cut::Never;
    sync_until_rows(&wallet, "the bump to leave the list", |rows| {
        rows.len() == 1
            && rows[0].txid == original
            && rows[0].state == OnchainBroadcastState::Accepted
    })
    .await;

    // The only coin left is the original's change: a payment to someone else spends it.
    let other = node_address().await;
    let payment = sent_txid(
        &wallet
            .clone()
            .send_to_address(other.clone(), 20_000, rate(2), None)
            .await
            .unwrap(),
    );
    assert!(spends_a_coin_of(&payment, &[(original.clone(), 0), (original.clone(), 1)]).await);

    let broadcasts = relay.broadcasts.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        wallet.clone().rebroadcast_transaction(bump.clone()).await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    assert_eq!(
        relay.broadcasts.load(std::sync::atomic::Ordering::SeqCst),
        broadcasts
    );
    assert!(mempool_entry(&original).await.is_some() && mempool_entry(&payment).await.is_some());
    mine(1).await;
    sync_until_rows(&wallet, "both to confirm", |rows| rows.is_empty()).await;
    assert_eq!(received_at(&recipient).await, 40_000);
    assert_eq!(received_at(&other).await, 20_000);
    wallet.stop().await.unwrap();
}

/// B-L4 of review round 3, and the fee rule of round 4. The server lost a payment that
/// the node still holds. A new send to the address has to spend its coin, and the node
/// takes it only as a replacement. The wallet does not raise the rate on its own: every
/// call names the rate a replacement needs, and at that rate the node takes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_send_forced_onto_a_dropped_payments_coin_replaces_it_at_the_node() {
    let relay = start_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        relay.url.clone(),
        dir.path(),
    )
    .await;
    fund_confirmed(&wallet, &[(NativeSegwit, 200_000), (NativeSegwit, 150_000)]).await;
    wallet.set_eviction_grace_for_test(0);
    let recipient = node_address().await;
    let held = sent_txid(
        &wallet
            .clone()
            .send_to_address(recipient.clone(), 40_000, rate(20), None)
            .await
            .unwrap(),
    );
    let held_fee = sats(&mempool_entry(&held).await.unwrap()["fees"]["base"]);
    let held_coins = inputs_of(&held).await;

    // The server stops listing it, as one with a full mempool does. The node keeps it.
    relay.hidden.lock().unwrap().push(held.clone());
    sync_until_rows(&wallet, "the payment to be dropped", |rows| {
        rows.len() == 1 && rows[0].state == OnchainBroadcastState::Dropped
    })
    .await;
    assert!(mempool_entry(&held).await.is_some());

    // A new payment at 1 sat/vB would be refused by the node as a replacement that pays
    // too little. The quote, the prepared send and the send say what it takes.
    let quote = wallet
        .clone()
        .calculate_total_fee(recipient.clone(), 25_000, rate(1), None)
        .await;
    let Err(OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu }) = quote else {
        panic!("{quote:?}");
    };
    let too_low = OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu };
    assert_eq!(
        wallet
            .clone()
            .prepare_send_to_address(recipient.clone(), 25_000, rate(1), None)
            .await
            .err(),
        Some(too_low.clone())
    );
    assert_eq!(
        wallet
            .clone()
            .send_to_address(recipient.clone(), 25_000, rate(1), None)
            .await,
        Err(too_low)
    );
    assert!(mempool_entry(&held).await.is_some());

    let min = OnchainFeeRate {
        sat_per_kwu: min_sat_per_kwu,
    };
    let quote = wallet
        .clone()
        .calculate_total_fee(recipient.clone(), 25_000, min, None)
        .await
        .unwrap();
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient.clone(), 25_000, min, None)
        .await
        .unwrap();
    assert_eq!(prepared.mining_fee_sats(), quote);
    assert!(quote > held_fee, "{quote} does not beat {held_fee}");
    // The rate named and no more.
    assert!(quote <= (min_sat_per_kwu * (prepared.weight_units() + 40)).div_ceil(1000));
    let forced = sent_txid(&prepared.broadcast().await.unwrap());
    assert!(spends_a_coin_of(&forced, &held_coins).await);
    // The node took it in place of the old one.
    assert!(mempool_entry(&forced).await.is_some());
    assert!(mempool_entry(&held).await.is_none());
    assert_eq!(
        sats(&mempool_entry(&forced).await.unwrap()["fees"]["base"]),
        quote
    );
    relay.hidden.lock().unwrap().clear();
    mine(1).await;
    sync_until_rows(&wallet, "the payment to confirm", |rows| rows.is_empty()).await;
    assert_eq!(received_at(&recipient).await, 25_000);
    wallet.stop().await.unwrap();
}

/// B-H1 of review round 3. The node is restarted and comes back with an empty mempool,
/// which takes a fee bump with it. The transaction the bump replaced must not come back
/// as if it were the payment, and a second payment to the address must not be able to
/// confirm beside the bump, which other nodes still have.
///
/// The test restarts the node itself, with the command in
/// `ONCHAIN_WALLET_RESTART_BITCOIND`, and needs a node that
/// does not keep its mempool over a restart (`persistmempool=0`). See the README.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind with persistmempool=0 and ONCHAIN_WALLET_RESTART_BITCOIND"]
async fn regtest_a_fee_bump_lost_in_a_node_restart_does_not_free_its_address() {
    assert_eq!(
        rpc("getmempoolinfo", json!([])).await["loaded"],
        json!(true)
    );
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        dir.path(),
    )
    .await;
    fund_confirmed(&wallet, &[(NativeSegwit, 200_000), (NativeSegwit, 150_000)]).await;
    wallet.set_eviction_grace_for_test(0);
    let funded = wallet.clone().balance().await.unwrap();
    // The recipient is not the node's own wallet, which would put a payment to itself
    // back into the mempool when it starts.
    let recipient_dir = tempfile::tempdir().unwrap();
    let recipient_wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        recipient_dir.path(),
    )
    .await;
    let recipient = recipient_wallet.clone().new_address().await.unwrap();
    let original = sent_txid(
        &wallet
            .clone()
            .send_to_address(recipient.clone(), 30_000, rate(2), None)
            .await
            .unwrap(),
    );
    let coins = inputs_of(&original).await;
    let bump = sent_txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.clone(), rate(8))
            .await
            .unwrap(),
    );
    server_lists(&bump, true).await;
    sync_until_rows(&wallet, "the bump to be listed", |rows| {
        rows.len() == 1 && rows[0].txid == bump && rows[0].state == OnchainBroadcastState::Accepted
    })
    .await;
    let bump_hex = raw_tx(&bump).await;
    let counted_with_bump = wallet.clone().balance().await.unwrap().total_sats;

    // The restart. Other nodes keep the bump.
    restart_node().await;
    assert!(
        mempool_entry(&bump).await.is_none(),
        "the node kept its mempool: start it with persistmempool=0"
    );

    // Syncs right after the restart drop nothing, however many: the node may still be
    // loading its mempool. electrs may need a moment to reach the node again.
    let started = Instant::now();
    let mut synced = 0;
    while synced < 4 {
        if wallet.clone().sync().await.is_ok() {
            synced += 1;
            let rows = pending_rows(&wallet).await;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].state, OnchainBroadcastState::Accepted);
        }
        assert!(started.elapsed() < WAIT, "no sync after the restart");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(
        wallet.clone().balance().await.unwrap().total_sats,
        counted_with_bump
    );
    // A new block that the server shows without the bump says the mempool is not just
    // loading: the sync that brings it drops the bump.
    mine(1).await;
    let started = Instant::now();
    loop {
        if wallet.clone().sync().await.is_ok() {
            let rows = pending_rows(&wallet).await;
            if rows.len() == 1 && rows[0].state == OnchainBroadcastState::Dropped {
                assert_eq!(rows[0].txid, bump);
                break;
            }
        }
        assert!(started.elapsed() < WAIT, "the bump was not dropped");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // Neither the bump nor what it replaced counts: the coins are back, and the
    // original's change is not there to spend.
    let listed: Vec<String> = wallet
        .clone()
        .list_transactions()
        .await
        .unwrap()
        .into_iter()
        .map(|tx| tx.txid)
        .collect();
    assert!(!listed.contains(&bump) && !listed.contains(&original));
    assert_eq!(wallet.clone().balance().await.unwrap(), funded);
    wallet.clone().sync().await.unwrap();
    assert_eq!(wallet.clone().balance().await.unwrap(), funded);

    // A second payment to the address spends the coin of the lost one, at the rate a
    // replacement of it needs.
    let second = sent_txid(
        &at_the_rate_named(rate(2), |rate| {
            wallet
                .clone()
                .send_to_address(recipient.clone(), 20_000, rate, None)
        })
        .await
        .unwrap(),
    );
    assert!(spends_a_coin_of(&second, &coins).await);
    // A node that kept the bump relays it. Only one of the two can be in the mempool.
    let refusal = relay_to_node(&bump_hex).await;
    let both = mempool_entry(&bump).await.is_some() && mempool_entry(&second).await.is_some();
    assert!(
        !both,
        "the bump and the second payment are both in the mempool: {refusal:?}"
    );
    // The second payment paid as a replacement of the bump, so the node keeps it.
    assert!(refusal.is_some() && mempool_entry(&second).await.is_some());
    mine(1).await;
    sync_until_rows(&wallet, "the payment to confirm", |rows| rows.is_empty()).await;
    let paid = sync_until(&recipient_wallet, "the payment to arrive", |balance| {
        balance.confirmed_sats > 0
    })
    .await
    .total_sats;
    assert!(
        paid == 20_000 || paid == 30_000,
        "paid {paid} for one payment"
    );
    recipient_wallet.stop().await.unwrap();
    wallet.stop().await.unwrap();
}

// ── Review round 4 ──────────────────────────────────────────────────────

fn kwu(sat_per_kwu: u64) -> OnchainFeeRate {
    OnchainFeeRate { sat_per_kwu }
}

fn named_min(error: OnchainWalletError) -> u64 {
    match error {
        OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu } => min_sat_per_kwu,
        other => panic!("{other:?}"),
    }
}

/// Mines a block with only `txids` in it.
async fn mine_only(txids: &[&str]) {
    let address = node_address().await;
    let reply = rpc_try("generateblock", json!([address, txids])).await;
    assert!(reply["error"].is_null(), "{reply}");
}

/// H1 of review round 4. Fifteen fee bumps of one payment, each taken by the node, each
/// at the rate asked for. Past twelve versions a bump used to pay the fees of all of
/// them together.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_fifteen_fee_bumps_each_pay_their_rate_and_are_taken_by_the_node() {
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        dir.path(),
    )
    .await;
    fund_confirmed(&wallet, &[(NativeSegwit, 30_000)]).await;
    let recipient = node_address().await;
    let mut txid = sent_txid(
        &wallet
            .clone()
            .send_to_address(recipient.clone(), 5_000, rate(1), None)
            .await
            .unwrap(),
    );
    let mut last_fee = sats(&mempool_entry(&txid).await.unwrap()["fees"]["base"]);
    for bump in 1..=15u64 {
        if bump % 4 == 0 {
            wallet.clone().sync().await.unwrap();
        }
        let asked = rate(1 + 2 * bump);
        let result = wallet
            .clone()
            .bump_fee_by_rbf(txid.clone(), asked)
            .await
            .unwrap_or_else(|error| panic!("bump {bump}: {error:?}"));
        let replaced = txid;
        txid = sent_txid(&result);
        let entry = mempool_entry(&txid)
            .await
            .unwrap_or_else(|| panic!("the node did not take bump {bump}"));
        assert!(mempool_entry(&replaced).await.is_none());
        let fee = sats(&entry["fees"]["base"]);
        let weight = entry["weight"].as_u64().unwrap();
        assert!(fee * 1000 >= asked.sat_per_kwu * weight, "bump {bump}");
        assert!(
            fee <= (asked.sat_per_kwu * (weight + 40)).div_ceil(1000) + 2,
            "bump {bump} pays {fee} for {weight} units at {}",
            asked.sat_per_kwu
        );
        assert!(fee > last_fee);
        last_fee = fee;
    }
    mine(1).await;
    sync_until_rows(&wallet, "the payment to confirm", |rows| rows.is_empty()).await;
    assert_eq!(received_at(&recipient).await, 5_000);
    assert_eq!(
        wallet.clone().balance().await.unwrap().total_sats,
        30_000 - 5_000 - last_fee
    );
    give_back(&wallet).await;
    wallet.stop().await.unwrap();
}

/// 4 of review round 4. A send forced onto the coin of a payment the node still holds is
/// a replacement of it, and the node refuses a replacement that adds an unconfirmed coin.
/// The wallet adds confirmed coins only.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_forced_send_adds_no_unconfirmed_coin() {
    let relay = start_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        relay.url.clone(),
        dir.path(),
    )
    .await;
    fund_confirmed(&wallet, &[(NativeSegwit, 10_000), (NativeSegwit, 30_000)]).await;
    wallet.set_eviction_grace_for_test(0);
    let coins = wallet.clone().list_spendable_outputs().await.unwrap();
    let coin = |sats: u64| {
        let coin = coins.iter().find(|coin| coin.value_sats == sats).unwrap();
        Some(vec![OnchainOutPoint {
            txid: coin.txid.clone(),
            vout: coin.vout,
        }])
    };
    let recipient = node_address().await;
    let held = sent_txid(
        &wallet
            .clone()
            .send_to_address(recipient.clone(), 4_000, rate(2), coin(10_000))
            .await
            .unwrap(),
    );
    let held_coins = inputs_of(&held).await;
    // A payment to someone else from the large coin: its change is unconfirmed.
    let other = sent_txid(
        &wallet
            .clone()
            .send_to_address(node_address().await, 10_000, rate(2), coin(30_000))
            .await
            .unwrap(),
    );
    relay.hidden.lock().unwrap().push(held.clone());
    sync_until_rows(&wallet, "the payment to be dropped", |rows| {
        rows.iter()
            .any(|row| row.txid == held && row.state == OnchainBroadcastState::Dropped)
    })
    .await;
    assert!(mempool_entry(&held).await.is_some());

    // The amount needs the change. Nothing is built: the node would refuse it.
    let broadcasts = relay.broadcasts.load(std::sync::atomic::Ordering::SeqCst);
    for asked in [rate(1), rate(50)] {
        assert_eq!(
            wallet
                .clone()
                .send_to_address(recipient.clone(), 12_000, asked, None)
                .await,
            Err(OnchainWalletError::InsufficientFunds)
        );
    }
    assert_eq!(
        relay.broadcasts.load(std::sync::atomic::Ordering::SeqCst),
        broadcasts
    );

    // The other payment confirms, alone. Its change can be added now, and the node takes
    // the send in place of the payment it held.
    mine_only(&[&other]).await;
    sync_until_rows(&wallet, "the other payment to confirm", |rows| {
        rows.len() == 1 && rows[0].txid == held
    })
    .await;
    assert!(mempool_entry(&held).await.is_some());
    let forced = sent_txid(
        &at_the_rate_named(rate(1), |rate| {
            wallet
                .clone()
                .send_to_address(recipient.clone(), 12_000, rate, None)
        })
        .await
        .unwrap(),
    );
    assert!(spends_a_coin_of(&forced, &held_coins).await);
    assert_eq!(inputs_of(&forced).await.len(), 2);
    assert!(mempool_entry(&forced).await.is_some());
    assert!(mempool_entry(&held).await.is_none());
    relay.hidden.lock().unwrap().clear();
    mine(1).await;
    sync_until_rows(&wallet, "the payment to confirm", |rows| rows.is_empty()).await;
    assert_eq!(received_at(&recipient).await, 12_000);
    give_back(&wallet).await;
    wallet.stop().await.unwrap();
}

/// 5 of review round 4. The server lost a payment and the child that paid for it; the
/// node holds both. A replacement of the payment takes the child out too, and the node
/// asks for the fees of both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_replacement_pays_for_the_child_of_what_it_replaces() {
    let relay = start_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        relay.url.clone(),
        dir.path(),
    )
    .await;
    fund_confirmed(&wallet, &[(NativeSegwit, 40_000)]).await;
    wallet.set_eviction_grace_for_test(0);
    let recipient = node_address().await;
    let parent = sent_txid(
        &wallet
            .clone()
            .send_to_address(recipient.clone(), 4_000, rate(1), None)
            .await
            .unwrap(),
    );
    let child = sent_txid(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.clone(), Some(rate(60)), None)
            .await
            .unwrap(),
    );
    let parent_fee = sats(&mempool_entry(&parent).await.unwrap()["fees"]["base"]);
    let child_fee = sats(&mempool_entry(&child).await.unwrap()["fees"]["base"]);
    *relay.hidden.lock().unwrap() = vec![parent.clone(), child.clone()];
    sync_until_rows(&wallet, "both to be dropped", |rows| {
        rows.len() == 2
            && rows
                .iter()
                .all(|row| row.state == OnchainBroadcastState::Dropped)
    })
    .await;
    assert!(mempool_entry(&parent).await.is_some() && mempool_entry(&child).await.is_some());

    // 3 sat/vB beats the parent on its own. The node would refuse it for the child.
    let min = named_min(
        wallet
            .clone()
            .bump_fee_by_rbf(parent.clone(), rate(3))
            .await
            .unwrap_err(),
    );
    let bump = sent_txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(parent.clone(), kwu(min))
            .await
            .unwrap(),
    );
    let entry = mempool_entry(&bump)
        .await
        .expect("the node did not take the replacement");
    assert!(mempool_entry(&parent).await.is_none() && mempool_entry(&child).await.is_none());
    let fee = sats(&entry["fees"]["base"]);
    let weight = entry["weight"].as_u64().unwrap();
    assert!(fee > parent_fee + child_fee);
    assert!(fee <= (min * (weight + 40)).div_ceil(1000) + 2);
    relay.hidden.lock().unwrap().clear();
    mine(1).await;
    sync_until_rows(&wallet, "the payment to confirm", |rows| rows.is_empty()).await;
    assert_eq!(received_at(&recipient).await, 4_000);
    give_back(&wallet).await;
    wallet.stop().await.unwrap();
}

/// The node relays 25 unconfirmed transactions in a row and refuses the 26th. The wallet
/// builds the 25 and says why it does not build another.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_chain_of_twenty_five_is_taken_and_a_twenty_sixth_is_not_built() {
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        dir.path(),
    )
    .await;
    fund_confirmed(&wallet, &[(NativeSegwit, 300_000)]).await;
    let recipient = node_address().await;
    let mut chain = Vec::new();
    for _ in 0..25 {
        chain.push(sent_txid(
            &wallet
                .clone()
                .send_to_address(recipient.clone(), 2_000, rate(2), None)
                .await
                .unwrap(),
        ));
    }
    let last = mempool_entry(&chain[24]).await.expect("the 25th is in");
    assert_eq!(last["ancestorcount"], json!(25));
    assert_eq!(
        mempool_entry(&chain[0]).await.unwrap()["descendantcount"],
        json!(25)
    );
    let broadcasts = wallet
        .clone()
        .list_pending_broadcasts()
        .await
        .unwrap()
        .len();
    assert_eq!(broadcasts, 25);
    for amount in [2_000, 150_000] {
        assert_eq!(
            wallet
                .clone()
                .send_to_address(recipient.clone(), amount, rate(2), None)
                .await,
            Err(OnchainWalletError::TooManyUnconfirmedAncestors)
        );
    }
    // More than the wallet holds is not about the chain.
    assert_eq!(
        wallet
            .clone()
            .send_to_address(recipient.clone(), 500_000, rate(2), None)
            .await,
        Err(OnchainWalletError::InsufficientFunds)
    );
    // The node says the same of a 26th: a child of the last, which the wallet does not
    // build either.
    assert_eq!(
        wallet
            .clone()
            .accelerate_by_cpfp(chain[24].clone(), Some(rate(5)), None)
            .await
            .err(),
        Some(OnchainWalletError::TooManyUnconfirmedAncestors)
    );
    // The first one confirms, alone: there is room for one more, and the node takes it.
    mine_only(&[&chain[0]]).await;
    sync_until_rows(&wallet, "the first to confirm", |rows| rows.len() == 24).await;
    let next = sent_txid(
        &wallet
            .clone()
            .send_to_address(recipient.clone(), 2_000, rate(2), None)
            .await
            .unwrap(),
    );
    assert_eq!(
        mempool_entry(&next).await.expect("the next is in")["ancestorcount"],
        json!(25)
    );
    mine(1).await;
    sync_until_rows(&wallet, "the chain to confirm", |rows| rows.is_empty()).await;
    assert_eq!(received_at(&recipient).await, 26 * 2_000);
    wallet.stop().await.unwrap();
}

/// L2 of review round 5. The change of a payment is the wallet's whole balance, and a
/// second payment made from it is lost by the server while the node keeps it. A payment
/// to someone else is made from that change, unconfirmed as it is: the node takes it as
/// a replacement of the second, because the second spent from the same transaction.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_unconfirmed_change_a_dropped_payment_spent_pays_someone_else() {
    let relay = start_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        relay.url.clone(),
        dir.path(),
    )
    .await;
    fund_confirmed(&wallet, &[(NativeSegwit, 300_000)]).await;
    wallet.set_eviction_grace_for_test(0);
    let first_to = node_address().await;
    let first = sent_txid(
        &wallet
            .clone()
            .send_to_address(first_to.clone(), 100_000, rate(2), None)
            .await
            .unwrap(),
    );
    let second_to = node_address().await;
    let second = sent_txid(
        &wallet
            .clone()
            .send_to_address(second_to.clone(), 50_000, rate(2), None)
            .await
            .unwrap(),
    );
    let change = inputs_of(&second).await;
    assert!(change.iter().all(|(txid, _)| *txid == first), "{change:?}");

    // The server stops listing the second payment. The node keeps it.
    relay.hidden.lock().unwrap().push(second.clone());
    sync_until_rows(&wallet, "the second payment to be dropped", |rows| {
        rows.iter()
            .any(|row| row.txid == second && row.state == OnchainBroadcastState::Dropped)
    })
    .await;
    assert!(mempool_entry(&second).await.is_some());

    // The balance is the unconfirmed change alone. A payment to someone else names the
    // rate that replaces the second payment, and at that rate the node takes it.
    let third_to = node_address().await;
    let min = named_min(
        wallet
            .clone()
            .calculate_total_fee(third_to.clone(), 30_000, rate(2), None)
            .await
            .unwrap_err(),
    );
    let third = sent_txid(
        &wallet
            .clone()
            .send_to_address(third_to.clone(), 30_000, kwu(min), None)
            .await
            .unwrap(),
    );
    assert_eq!(inputs_of(&third).await, change);
    assert!(mempool_entry(&third).await.is_some());
    assert!(mempool_entry(&second).await.is_none());
    assert!(mempool_entry(&first).await.is_some());

    relay.hidden.lock().unwrap().clear();
    mine(1).await;
    sync_until_rows(&wallet, "the payments to confirm", |rows| rows.is_empty()).await;
    assert_eq!(received_at(&first_to).await, 100_000);
    assert_eq!(received_at(&second_to).await, 0);
    assert_eq!(received_at(&third_to).await, 30_000);
    wallet.stop().await.unwrap();
}

// ── An address type that was taken off ──────────────────────────────────

/// Runs `ONCHAIN_WALLET_RESTART_BITCOIND` and waits for the node to answer again. The
/// node must not keep its mempool over a restart (`persistmempool=0`).
async fn restart_node() {
    let restart = std::env::var("ONCHAIN_WALLET_RESTART_BITCOIND")
        .expect("set ONCHAIN_WALLET_RESTART_BITCOIND to the command that restarts bitcoind");
    let status = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(&restart)
        .stdout(std::process::Stdio::null())
        .status()
        .await
        .expect("the restart command did not run");
    assert!(status.success());
    let started = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let up = reqwest::Client::new()
            .post(
                std::env::var("ONCHAIN_WALLET_BITCOIND_RPC")
                    .unwrap_or_else(|_| "http://127.0.0.1:43782".into()),
            )
            .basic_auth("polaruser", Some("polarpass"))
            .json(&json!({ "jsonrpc": "1.0", "id": "t", "method": "getmempoolinfo", "params": [] }))
            .timeout(Duration::from_secs(5))
            .send()
            .await;
        if let Ok(response) = up {
            if let Ok(body) = response.json::<Value>().await {
                if body["result"]["loaded"] == json!(true) {
                    break;
                }
            }
        }
        assert!(started.elapsed() < WAIT, "bitcoind did not come back");
    }
}

fn state_in(rows: &[OnchainPendingBroadcast], txid: &str) -> Option<OnchainBroadcastState> {
    rows.iter()
        .find(|row| row.txid == txid)
        .map(|row| row.state)
}

fn all_rows(wallet: &OnchainWallet) -> String {
    wallet.store_for_test().query_for_test(
        "SELECT COALESCE(group_concat(state || ':' || kind, ','), '')
         FROM (SELECT * FROM broadcasts ORDER BY rowid)",
    )
}

/// Syncs that succeed, `count` of them: electrs has to find the node again first.
async fn syncs_that_succeed(wallet: &Arc<OnchainWallet>, count: usize) {
    let started = Instant::now();
    let mut synced = 0;
    while synced < count {
        if wallet.clone().sync().await.is_ok() {
            synced += 1;
        } else {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        assert!(started.elapsed() < WAIT, "no sync");
    }
}

/// Entries of an address type that was taken off, on a real node and electrs: listed in
/// the mempool, confirmed, lost and sent again, lost and dismissed, lost and bumped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind with persistmempool=0 and ONCHAIN_WALLET_RESTART_BITCOIND"]
async fn regtest_entries_of_a_removed_type_settle_in_each_outcome_after_a_node_restart() {
    use OnchainBroadcastState::{Accepted, Dropped};
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(vec![Taproot]),
        electrum_url(),
        dir.path(),
    )
    .await;
    fund_confirmed(
        &wallet,
        &[
            (NativeSegwit, 200_000),
            (Taproot, 60_000),
            (Taproot, 70_000),
            (Taproot, 80_000),
            (Taproot, 90_000),
        ],
    )
    .await;
    wallet.set_eviction_grace_for_test(0);
    let recipient_dir = tempfile::tempdir().unwrap();
    let recipient_wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        recipient_dir.path(),
    )
    .await;
    let mut coins: Vec<OnchainWalletUtxo> = wallet
        .clone()
        .list_spendable_outputs()
        .await
        .unwrap()
        .into_iter()
        .filter(|coin| coin.account.address_type == Taproot)
        .collect();
    coins.sort_by_key(|coin| coin.value_sats);
    assert_eq!(coins.len(), 4);
    let mut sent = Vec::new();
    let mut addresses = Vec::new();
    for coin in &coins {
        let address = recipient_wallet.clone().new_address().await.unwrap();
        let named = vec![OnchainOutPoint {
            txid: coin.txid.clone(),
            vout: coin.vout,
        }];
        sent.push(sent_txid(
            &wallet
                .clone()
                .send_all_to_address(address.clone(), rate(2), Some(named))
                .await
                .unwrap(),
        ));
        addresses.push(address);
    }
    let (a, b, c, d) = (
        sent[0].clone(),
        sent[1].clone(),
        sent[2].clone(),
        sent[3].clone(),
    );
    for txid in &sent {
        server_lists(txid, true).await;
    }
    sync_until_rows(&wallet, "all four listed", |rows| {
        rows.len() == 4 && rows.iter().all(|row| row.state == Accepted)
    })
    .await;

    wallet
        .clone()
        .remove_address_type_from_monitor(Taproot)
        .await
        .unwrap();
    assert_eq!(wallet.clone().balance().await.unwrap().total_sats, 200_000);
    // Listed in the mempool: accepted, through syncs.
    for _ in 0..3 {
        wallet.clone().sync().await.unwrap();
        wallet.age_misses_for_test(60);
        let rows = pending_rows(&wallet).await;
        assert!(
            rows.len() == 4 && rows.iter().all(|row| row.state == Accepted),
            "{rows:?}"
        );
    }

    // In a block: off the list.
    mine_only(&[&a]).await;
    sync_until_rows(&wallet, "the first to confirm", |rows| {
        state_in(rows, &a).is_none()
    })
    .await;
    let rows = pending_rows(&wallet).await;
    assert!(
        rows.len() == 3 && rows.iter().all(|row| row.state == Accepted),
        "{rows:?}"
    );

    // The node loses its mempool. Syncs right after each other drop nothing.
    restart_node().await;
    assert!(
        mempool_entry(&b).await.is_none(),
        "the node kept its mempool: start it with persistmempool=0"
    );
    for _ in 0..4 {
        syncs_that_succeed(&wallet, 1).await;
        let rows = pending_rows(&wallet).await;
        assert!(
            rows.len() == 3 && rows.iter().all(|row| row.state == Accepted),
            "{rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // A minute later the second miss drops them.
    wallet.age_misses_for_test(60);
    sync_until_rows(&wallet, "the three to be dropped", |rows| {
        rows.len() == 3 && rows.iter().all(|row| row.state == Dropped)
    })
    .await;
    assert_eq!(wallet.clone().balance().await.unwrap().total_sats, 200_000);

    // A new send to an address of one fails and names it.
    assert_eq!(
        wallet
            .clone()
            .send_to_address(addresses[3].clone(), 20_000, rate(2), None)
            .await,
        Err(OnchainWalletError::DroppedBroadcastPaysAddress { txid: d.clone() })
    );

    // The second is sent again.
    assert_eq!(
        resent_txid(
            &wallet
                .clone()
                .rebroadcast_transaction(b.clone())
                .await
                .unwrap()
        ),
        b
    );
    assert!(mempool_entry(&b).await.is_some());
    sync_until_rows(&wallet, "the second listed", |rows| {
        state_in(rows, &b) == Some(Accepted)
    })
    .await;
    for _ in 0..3 {
        wallet.clone().sync().await.unwrap();
        wallet.age_misses_for_test(60);
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
    assert_eq!(state_in(&pending_rows(&wallet).await, &b), Some(Accepted));

    // The fourth is bumped while its type is off: the hidden account signs, and the
    // confirmed coin of the type that is on pays the higher fee.
    let bumped = sent_txid(
        &at_the_rate_named(rate(5), |rate| {
            wallet.clone().bump_fee_by_rbf(d.clone(), rate)
        })
        .await
        .unwrap(),
    );
    assert!(mempool_entry(&bumped).await.is_some());
    assert_eq!(
        wallet
            .clone()
            .balance()
            .await
            .unwrap()
            .untrusted_pending_sats,
        0
    );

    // The third is dismissed, and its address is free.
    wallet
        .clone()
        .dismiss_dropped_broadcast(c.clone())
        .await
        .unwrap();
    assert!(state_in(&pending_rows(&wallet).await, &c).is_none());
    let again = sent_txid(
        &wallet
            .clone()
            .send_to_address(addresses[2].clone(), 20_000, rate(2), None)
            .await
            .unwrap(),
    );

    // The type comes back as it is: the coin of the dismissed one is the wallet's.
    wallet
        .clone()
        .add_address_type_to_monitor(Taproot)
        .await
        .unwrap();
    let spendable = wallet.clone().list_spendable_outputs().await.unwrap();
    let taproot: u64 = spendable
        .iter()
        .filter(|coin| coin.account.address_type == Taproot)
        .map(|coin| coin.value_sats)
        .sum();
    assert_eq!(taproot, 80_000, "{spendable:?}");

    mine(1).await;
    sync_until_rows(&wallet, "all to confirm", |rows| rows.is_empty()).await;
    sync_until(&recipient_wallet, "the payments", |balance| {
        balance.confirmed_sats > 0 && balance.untrusted_pending_sats == 0
    })
    .await;
    let received: Vec<String> = recipient_wallet
        .clone()
        .list_transactions()
        .await
        .unwrap()
        .into_iter()
        .map(|tx| tx.txid)
        .collect();
    for paid in [&a, &b, &again, &bumped] {
        assert!(received.contains(paid), "{paid} {received:?}");
    }
    assert!(!received.contains(&c) && !received.contains(&d));
    assert_eq!(received.len(), 4);
    mine(6).await;
    // The dismissed one is kept, unlisted, while its coin is unspent: a node may hold it.
    sync_until_rows(&wallet, "the other rows to go", |_| {
        all_rows(&wallet) == "dismissed:send_all"
    })
    .await;
    wallet.clone().sync().await.unwrap();
    assert_eq!(all_rows(&wallet), "dismissed:send_all");
    give_back(&wallet).await;
    give_back(&recipient_wallet).await;
    recipient_wallet.stop().await.unwrap();
    wallet.stop().await.unwrap();
}

/// A rebroadcast the node accepts forgets the miss from before it: the one sync that
/// then finds the server without the transaction drops nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind with persistmempool=0 and ONCHAIN_WALLET_RESTART_BITCOIND"]
async fn regtest_an_accepted_rebroadcast_forgets_the_miss_before_it_after_a_node_restart() {
    use OnchainBroadcastState::{Accepted, Dropped};
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        dir.path(),
    )
    .await;
    fund_confirmed(&wallet, &[(NativeSegwit, 200_000)]).await;
    let recipient_dir = tempfile::tempdir().unwrap();
    let recipient_wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        recipient_dir.path(),
    )
    .await;
    let recipient = recipient_wallet.clone().new_address().await.unwrap();
    let sent = sent_txid(
        &wallet
            .clone()
            .send_to_address(recipient.clone(), 30_000, rate(2), None)
            .await
            .unwrap(),
    );
    sync_until_rows(&wallet, "the payment listed", |rows| {
        state_in(rows, &sent) == Some(Accepted)
    })
    .await;
    let with_it = wallet.clone().balance().await.unwrap();

    // The node loses its mempool: the first miss, after the grace of 30 seconds.
    restart_node().await;
    assert!(mempool_entry(&sent).await.is_none());
    tokio::time::sleep(Duration::from_secs(31)).await;
    syncs_that_succeed(&wallet, 2).await;
    assert_eq!(
        state_in(&pending_rows(&wallet).await, &sent),
        Some(Accepted)
    );
    let missed_at = Instant::now();

    // The app sends it again and the node takes it.
    assert_eq!(
        resent_txid(
            &wallet
                .clone()
                .rebroadcast_transaction(sent.clone())
                .await
                .unwrap()
        ),
        sent
    );
    assert!(mempool_entry(&sent).await.is_some());
    let resent_at = Instant::now();

    // The node loses it again. More than a minute after the first miss, and past the
    // grace after the attempt, one sync drops nothing.
    restart_node().await;
    assert!(mempool_entry(&sent).await.is_none());
    while missed_at.elapsed() < Duration::from_secs(62)
        || resent_at.elapsed() < Duration::from_secs(31)
    {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    syncs_that_succeed(&wallet, 1).await;
    assert_eq!(
        state_in(&pending_rows(&wallet).await, &sent),
        Some(Accepted)
    );
    assert_eq!(wallet.clone().balance().await.unwrap(), with_it);
    // A second one right after it drops nothing either.
    syncs_that_succeed(&wallet, 1).await;
    assert_eq!(
        state_in(&pending_rows(&wallet).await, &sent),
        Some(Accepted)
    );
    // The server really was without it: a minute later it is dropped.
    wallet.age_misses_for_test(60);
    syncs_that_succeed(&wallet, 1).await;
    assert_eq!(state_in(&pending_rows(&wallet).await, &sent), Some(Dropped));
    assert_eq!(
        wallet.clone().balance().await.unwrap().spendable_sats,
        200_000
    );
    give_back(&wallet).await;
    recipient_wallet.stop().await.unwrap();
    wallet.stop().await.unwrap();
}

/// A fee bump that leaves no change, of a payment from a type that is then taken off:
/// the bump pays nothing to an account the app sees. The node has it and mines it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_live_bump_without_change_of_a_removed_type_stays_accepted() {
    use OnchainBroadcastState::Accepted;
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(vec![Taproot]),
        electrum_url(),
        dir.path(),
    )
    .await;
    fund_confirmed(&wallet, &[(NativeSegwit, 100_000), (Taproot, 80_000)]).await;
    let recipient_dir = tempfile::tempdir().unwrap();
    let recipient_wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        recipient_dir.path(),
    )
    .await;
    let recipient = recipient_wallet.clone().new_address().await.unwrap();
    let taproot: Vec<OnchainOutPoint> = wallet
        .clone()
        .list_spendable_outputs()
        .await
        .unwrap()
        .into_iter()
        .filter(|coin| coin.account.address_type == Taproot)
        .map(|coin| OnchainOutPoint {
            txid: coin.txid,
            vout: coin.vout,
        })
        .collect();
    let original = sent_txid(
        &wallet
            .clone()
            .send_to_address(recipient.clone(), 78_850, rate(1), Some(taproot))
            .await
            .unwrap(),
    );
    let bump = sent_txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.clone(), rate(8))
            .await
            .unwrap(),
    );
    assert_eq!(outputs_of(&bump).await, 1);
    sync_until_rows(&wallet, "the bump listed", |rows| {
        rows.len() == 1 && rows[0].txid == bump && rows[0].state == Accepted
    })
    .await;

    wallet
        .clone()
        .remove_address_type_from_monitor(Taproot)
        .await
        .unwrap();
    for _ in 0..3 {
        wallet.clone().sync().await.unwrap();
        wallet.age_misses_for_test(60);
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(mempool_entry(&bump).await.is_some());
    assert_eq!(
        state_in(&pending_rows(&wallet).await, &bump),
        Some(Accepted)
    );
    assert_eq!(wallet.clone().balance().await.unwrap().total_sats, 100_000);

    mine(7).await;
    sync_until_rows(&wallet, "the bump to leave the list", |rows| {
        rows.is_empty()
    })
    .await;
    wallet.clone().sync().await.unwrap();
    assert_eq!(all_rows(&wallet), "");
    // The payment is done with: a new one to the address is a new payment.
    wallet
        .clone()
        .calculate_total_fee(recipient.clone(), 20_000, rate(1), None)
        .await
        .unwrap();
    wallet
        .clone()
        .add_address_type_to_monitor(Taproot)
        .await
        .unwrap();
    wallet.clone().sync().await.unwrap();
    assert!(pending_rows(&wallet).await.is_empty());
    assert_eq!(wallet.clone().balance().await.unwrap().total_sats, 100_000);
    give_back(&wallet).await;
    give_back(&recipient_wallet).await;
    recipient_wallet.stop().await.unwrap();
    wallet.stop().await.unwrap();
}

// ── Events ──────────────────────────────────────────────────────────────

/// Syncs, taking the events of every sync into `told`, until `done` holds for them.
async fn sync_until_told(
    wallet: &Arc<OnchainWallet>,
    told: &mut Vec<String>,
    what: &str,
    done: impl Fn(&[String]) -> bool,
) {
    let started = Instant::now();
    loop {
        wallet.clone().sync().await.unwrap();
        let events = super::events::take_events(wallet).await;
        told.extend(events.iter().map(super::events::told));
        if done(told) {
            return;
        }
        assert!(
            started.elapsed() < WAIT,
            "timed out waiting for {what}: {told:?}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn start(txid: &str) -> &str {
    &txid[..6]
}

/// The node spends the inputs of its unconfirmed `payment` back to itself.
async fn cancel(payment: &str) {
    let mut total = 0u64;
    let mut spends = Vec::new();
    for (txid, vout) in inputs_of(payment).await {
        let previous = rpc("getrawtransaction", json!([txid, true])).await;
        total += sats(&previous["vout"][vout as usize]["value"]);
        spends.push(json!({ "txid": txid, "vout": vout, "sequence": 0xffff_fffdu32 }));
    }
    let back = node_address().await;
    let amount = total - 60_000;
    let btc = format!("{}.{:08}", amount / 100_000_000, amount % 100_000_000);
    let raw = rpc("createrawtransaction", json!([spends, [{ back: btc }]])).await;
    let signed = rpc("signrawtransactionwithwallet", json!([raw])).await;
    rpc("sendrawtransaction", json!([signed["hex"], 0])).await;
    assert!(mempool_entry(payment).await.is_none());
}

async fn replaceable_payment(address: &str) -> String {
    rpc(
        "sendtoaddress",
        json!([address, "0.00100000", "", "", false, true]),
    )
    .await
    .as_str()
    .unwrap()
    .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_events_tell_a_payment_received_replaced_confirmed_and_survive_a_restart() {
    fund_bitcoind().await;
    let dir = tempfile::tempdir().unwrap();
    let mnemonic = new_mnemonic();
    let wallet = open(&mnemonic, config(Vec::new()), electrum_url(), dir.path()).await;
    wallet.clone().sync().await.unwrap();
    let address = wallet.clone().new_address().await.unwrap();
    let mut told = Vec::new();

    let original = replaceable_payment(&address).await;
    sync_until_told(&wallet, &mut told, "the payment", |told| !told.is_empty()).await;
    assert_eq!(told, [format!("{} received", start(&original))]);

    let replacement = rpc("bumpfee", json!([original])).await["txid"]
        .as_str()
        .unwrap()
        .to_string();
    told.clear();
    sync_until_told(&wallet, &mut told, "the replacement", |told| {
        told.iter().any(|line| line.contains("replaced"))
    })
    .await;
    assert_eq!(
        told,
        [
            format!("{} received", start(&replacement)),
            format!("{} replaced by {}", start(&original), start(&replacement)),
        ]
    );

    // The app stops between the sync that stored the event and its acknowledgement.
    mine(1).await;
    sync_until(&wallet, "the confirmation", |balance| {
        balance.confirmed_sats == 100_000
    })
    .await;
    let stored = wallet.clone().list_pending_events(100).await.unwrap();
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert!(super::events::told(&stored[0])
        .starts_with(&format!("{} confirmed at ", start(&replacement))));
    wallet.clone().stop().await.unwrap();
    let wallet = open(&mnemonic, config(Vec::new()), electrum_url(), dir.path()).await;
    assert_eq!(
        wallet.clone().list_pending_events(100).await.unwrap(),
        stored
    );
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        wallet.clone().list_pending_events(100).await.unwrap(),
        stored
    );
    wallet
        .clone()
        .acknowledge_events(stored[0].id)
        .await
        .unwrap();
    wallet.clone().stop().await.unwrap();
    let wallet = open(&mnemonic, config(Vec::new()), electrum_url(), dir.path()).await;
    wallet.clone().sync().await.unwrap();
    assert_eq!(wallet.clone().list_pending_events(100).await.unwrap(), []);
    give_back(&wallet).await;
    wallet.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_events_tell_a_cancelled_payment_as_evicted() {
    fund_bitcoind().await;
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        dir.path(),
    )
    .await;
    wallet.clone().sync().await.unwrap();
    wallet.set_eviction_grace_for_test(0);
    let address = wallet.clone().new_address().await.unwrap();
    let mut told = Vec::new();
    let payment = replaceable_payment(&address).await;
    sync_until_told(&wallet, &mut told, "the payment", |told| !told.is_empty()).await;

    // The sender's new transaction pays the wallet nothing, so the wallet lists nothing
    // that spends the payment's inputs.
    cancel(&payment).await;
    told.clear();
    sync_until_told(&wallet, &mut told, "the eviction", |told| !told.is_empty()).await;
    assert_eq!(told, [format!("{} evicted", start(&payment))]);
    assert_eq!(wallet.clone().list_transactions().await.unwrap(), []);
    mine(1).await;
    wallet.clone().sync().await.unwrap();
    assert_eq!(wallet.clone().list_pending_events(100).await.unwrap(), []);
    wallet.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_events_tell_a_transaction_over_two_accounts_once() {
    fund_bitcoind().await;
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(vec![Taproot]),
        electrum_url(),
        dir.path(),
    )
    .await;
    wallet.clone().sync().await.unwrap();
    let segwit = wallet.clone().new_address().await.unwrap();
    let taproot = wallet.clone().new_address_for_type(Taproot).await.unwrap();
    let txid = rpc(
        "sendmany",
        json!(["", { segwit: "0.00030000", taproot: "0.00020000" }]),
    )
    .await
    .as_str()
    .unwrap()
    .to_string();

    // One account can see it a sync before the other: still one event.
    let started = Instant::now();
    let mut events = Vec::new();
    while wallet.clone().balance().await.unwrap().total_sats != 50_000 {
        assert!(started.elapsed() < WAIT, "timed out: {events:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        wallet.clone().sync().await.unwrap();
        events.extend(super::events::take_events(&wallet).await);
    }
    events.extend(super::events::take_events(&wallet).await);
    assert_eq!(
        events.iter().map(super::events::told).collect::<Vec<_>>(),
        [format!("{} received", start(&txid))]
    );

    mine(1).await;
    let mut told = Vec::new();
    sync_until_told(&wallet, &mut told, "the confirmation", |told| {
        !told.is_empty()
    })
    .await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].starts_with(&format!("{} confirmed at ", start(&txid))));
    wallet.clone().sync().await.unwrap();
    assert_eq!(wallet.clone().list_pending_events(100).await.unwrap(), []);
    give_back(&wallet).await;
    wallet.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_events_tell_a_reorg_and_the_new_confirmation() {
    fund_bitcoind().await;
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        dir.path(),
    )
    .await;
    wallet.clone().sync().await.unwrap();
    let address = wallet.clone().new_address().await.unwrap();
    let txid = send(&address, 200_000).await;
    mine(1).await;
    let mut told = Vec::new();
    sync_until_told(&wallet, &mut told, "the confirmation", |told| {
        told.iter().any(|line| line.contains("confirmed"))
    })
    .await;
    let old_block = rpc("getbestblockhash", json!([])).await;
    let old_height = rpc("getblockcount", json!([])).await.as_u64().unwrap();
    assert_eq!(
        told.last().unwrap(),
        &format!("{} confirmed at {old_height}", start(&txid))
    );

    // As in the reorg test above: one request, so electrs never sees a shorter chain.
    let miner = rpc("getnewaddress", json!([])).await;
    rpc_batch(vec![
        ("invalidateblock", json!([old_block])),
        ("generateblock", json!([miner, []])),
        ("generateblock", json!([miner, []])),
    ])
    .await;
    told.clear();
    sync_until_told(&wallet, &mut told, "the reorg", |told| !told.is_empty()).await;
    assert_eq!(told, [format!("{} reorged", start(&txid))]);

    mine(1).await;
    told.clear();
    sync_until_told(&wallet, &mut told, "the new confirmation", |told| {
        !told.is_empty()
    })
    .await;
    assert_eq!(
        told,
        [format!("{} confirmed at {}", start(&txid), old_height + 2)]
    );
    give_back(&wallet).await;
    wallet.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_events_tell_a_send_and_its_fee_bump_as_the_apps_own() {
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(
        &new_mnemonic(),
        config(Vec::new()),
        electrum_url(),
        dir.path(),
    )
    .await;
    wallet.clone().sync().await.unwrap();
    fund_confirmed(&wallet, &[(NativeSegwit, 200_000)]).await;
    super::events::take_events(&wallet).await;

    let recipient = node_address().await;
    let original = sent_txid(
        &wallet
            .clone()
            .send_to_address(recipient.clone(), 80_000, rate(2), None)
            .await
            .unwrap(),
    );
    let events = super::events::take_events(&wallet).await;
    assert_eq!(
        events.iter().map(super::events::told).collect::<Vec<_>>(),
        [format!("{} received own", start(&original))]
    );
    let sent = super::events::transaction(&events[0]);
    let fee = sent.fee_sats.unwrap();
    assert_eq!(sent.amount_sats, -(80_000 + fee as i64));
    assert_eq!(sent.address.as_deref(), Some(recipient.as_str()));

    let bump = sent_txid(
        &at_the_rate_named(rate(10), |rate| {
            wallet.clone().bump_fee_by_rbf(original.clone(), rate)
        })
        .await
        .unwrap(),
    );
    let mut told: Vec<String> = super::events::take_events(&wallet)
        .await
        .iter()
        .map(super::events::told)
        .collect();
    assert_eq!(
        told,
        [
            format!("{} received own", start(&bump)),
            format!("{} replaced by {} own", start(&original), start(&bump)),
        ]
    );

    // The server telling what the wallet already lists is no news.
    mine(1).await;
    told.clear();
    sync_until_told(&wallet, &mut told, "the confirmation", |told| {
        !told.is_empty()
    })
    .await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].starts_with(&format!("{} confirmed at ", start(&bump))));
    give_back(&wallet).await;
    wallet.stop().await.unwrap();
}
