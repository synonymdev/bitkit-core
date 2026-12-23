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
}

/// Makes sure bitcoind's own wallet can pay.
async fn fund_bitcoind() {
    if rpc("getbalance", json!([])).await.as_f64().unwrap_or(0.0) < 1.0 {
        mine(101).await;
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
