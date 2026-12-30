//! The same calls against a real regtest chain: bitcoind and electrs from bitkit-docker
//! (`docker compose up -d bitcoind electrs`). Run them with
//! `cargo test --lib modules::onchain::characterisation::regtest -- --ignored --test-threads=1`.
//!
//! `ONCHAIN_WALLET_ELECTRUM` and `ONCHAIN_WALLET_BITCOIND_RPC` override the defaults, as for
//! the regtest tests of `onchain_wallet`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bitcoin::{Transaction, TxOut};
use miniscript::psbt::PsbtExt;
use serde_json::{json, Value};

use super::*;

const WAIT: Duration = Duration::from_secs(90);

fn electrum_url() -> String {
    std::env::var("ONCHAIN_WALLET_ELECTRUM").unwrap_or_else(|_| "tcp://127.0.0.1:60001".into())
}

async fn rpc_try(method: &str, params: Value) -> Value {
    let url = std::env::var("ONCHAIN_WALLET_BITCOIND_RPC")
        .unwrap_or_else(|_| "http://127.0.0.1:43782".into());
    reqwest::Client::new()
        .post(url)
        .basic_auth("polaruser", Some("polarpass"))
        .json(
            &json!({ "jsonrpc": "1.0", "id": "onchain-test", "method": method, "params": params }),
        )
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .expect("bitcoind RPC is not reachable")
        .json()
        .await
        .unwrap()
}

async fn rpc(method: &str, params: Value) -> Value {
    let response = rpc_try(method, params).await;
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

/// Makes sure bitcoind's own wallet can pay. See `fund_bitcoind` of the `onchain_wallet` tests.
async fn fund_bitcoind() {
    let young = rpc("getblockcount", json!([])).await.as_u64().unwrap_or(0) < 1_000;
    if young && rpc("getbalance", json!([])).await.as_f64().unwrap_or(0.0) < 1.0 {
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

async fn node_address() -> String {
    rpc("getnewaddress", json!([]))
        .await
        .as_str()
        .unwrap()
        .to_string()
}

fn new_mnemonic() -> String {
    let entropy: [u8; 16] = rand::random();
    bip39::Mnemonic::from_entropy(&entropy).unwrap().to_string()
}

/// What the node's mempool says `txid` pays and weighs: (fee in sats, vsize).
async fn mempool_fee(txid: &str) -> (u64, u64) {
    let entry = rpc("getmempoolentry", json!([txid])).await;
    let fee = (entry["fees"]["base"].as_f64().unwrap() * 100_000_000.0).round() as u64;
    (fee, entry["vsize"].as_u64().unwrap())
}

/// Calls `ready` until it is true: electrs indexes a block a moment after the node has it.
async fn until<F, Fut>(what: &str, mut ready: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + WAIT;
    while !ready().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn wallet_params(keys: &Keys, kind: AccountType) -> WalletParams {
    WalletParams {
        extended_key: keys.account_xpub(kind, 0),
        electrum_url: electrum_url(),
        fingerprint: Some(keys.fingerprint()),
        network: Some(Network::Regtest),
        account_type: Some(kind),
    }
}

async fn balance_of(keys: &Keys, kind: AccountType) -> u64 {
    get_account_info(
        &keys.account_xpub(kind, 0),
        &electrum_url(),
        Some(Network::Regtest),
        None,
        Some(kind),
    )
    .await
    .unwrap()
    .balance
}

/// For every script type: a composed PSBT, signed by its key origins alone, is taken by the
/// node, pays the fee the result names and at least the rate asked for, and the account shows
/// the payment and its change afterwards.
#[tokio::test]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_composed_payment_is_accepted_for_every_script_type() {
    fund_bitcoind().await;
    let keys = Keys::of(&new_mnemonic());
    for kind in KINDS {
        send(&keys.address(kind, 0, 0, 0), 60_000).await;
        send(&keys.address(kind, 0, 0, 1), 50_000).await;
    }
    mine(1).await;
    for kind in KINDS {
        until("the funding", || async {
            balance_of(&keys, kind).await == 110_000
        })
        .await;
    }

    for kind in KINDS {
        let to = node_address().await;
        for (selection, sats, rate) in [
            (None, 30_000, 2.0_f32),
            (Some(CoinSelection::LargestFirst), 20_000, 3.5),
        ] {
            let results = compose_transaction(ComposeParams {
                wallet: wallet_params(&keys, kind),
                outputs: vec![ComposeOutput::Payment {
                    address: to.clone(),
                    amount_sats: sats,
                }],
                fee_rates: vec![rate],
                coin_selection: selection,
            })
            .await;
            let ComposeResult::Success { psbt, fee, .. } = &results[0] else {
                panic!("{kind:?}: {:?}", results[0]);
            };
            let mut psbt = decode_psbt(psbt);
            let prevouts: Vec<TxOut> = psbt_prevouts(&psbt);
            psbt.sign(&keys.master, &keys.secp)
                .unwrap_or_else(|(_, errors)| panic!("{kind:?}: {errors:?}"));
            psbt.finalize_mut(&keys.secp)
                .unwrap_or_else(|errors| panic!("{kind:?}: {errors:?}"));
            let tx: Transaction = psbt.extract_tx_unchecked_fee_rate();
            verify_transaction(&tx, &prevouts);

            let before = balance_of(&keys, kind).await;
            let hex = bitcoin::consensus::encode::serialize_hex(&tx);
            let txid = rpc("sendrawtransaction", json!([hex])).await;
            let txid = txid.as_str().unwrap();
            let (node_fee, vsize) = mempool_fee(txid).await;
            assert_eq!(node_fee, *fee, "{kind:?}");
            assert!(
                node_fee as f32 >= rate * vsize as f32,
                "{kind:?}: {node_fee} sats for {vsize} vB is under {rate} sat/vB"
            );
            // The next compose has to see this payment, or it spends the same coins.
            until("the payment in the mempool", || async {
                balance_of(&keys, kind).await < before
            })
            .await;
        }
        mine(1).await;
        let detail_key = keys.account_xpub(kind, 0);
        until("the block", || async {
            let history = get_transaction_history(
                &detail_key,
                &electrum_url(),
                Some(Network::Regtest),
                Some(kind),
            )
            .await
            .unwrap();
            history.tx_count == 4 && history.transactions.iter().all(|tx| tx.confirmations > 0)
        })
        .await;
        let history = get_transaction_history(
            &detail_key,
            &electrum_url(),
            Some(Network::Regtest),
            Some(kind),
        )
        .await
        .unwrap();
        let fees: u64 = history
            .transactions
            .iter()
            .filter(|tx| tx.sent > 0)
            .map(|tx| tx.fee.unwrap())
            .sum();
        assert_eq!(
            history.balance.confirmed,
            110_000 - 50_000 - fees,
            "{kind:?}"
        );
        assert_eq!(history.balance.total, history.balance.confirmed, "{kind:?}");
    }
}

/// A send-max empties the account into one output the node accepts.
#[tokio::test]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_send_max_empties_the_account() {
    fund_bitcoind().await;
    let keys = Keys::of(&new_mnemonic());
    let kind = AccountType::NativeSegwit;
    send(&keys.address(kind, 0, 0, 0), 40_000).await;
    send(&keys.address(kind, 0, 0, 3), 25_000).await;
    mine(1).await;
    send(&keys.address(kind, 0, 1, 0), 15_000).await;
    until("the funding", || async {
        balance_of(&keys, kind).await == 80_000
    })
    .await;

    let results = compose_transaction(ComposeParams {
        wallet: wallet_params(&keys, kind),
        outputs: vec![ComposeOutput::SendMax {
            address: node_address().await,
        }],
        fee_rates: vec![4.0],
        coin_selection: None,
    })
    .await;
    let ComposeResult::Success {
        psbt,
        fee,
        total_spent,
        ..
    } = &results[0]
    else {
        panic!("{:?}", results[0]);
    };
    assert_eq!(*total_spent, 80_000);
    let mut psbt = decode_psbt(psbt);
    assert_eq!(psbt.unsigned_tx.input.len(), 3);
    assert_eq!(psbt.unsigned_tx.output.len(), 1);
    psbt.sign(&keys.master, &keys.secp).unwrap();
    psbt.finalize_mut(&keys.secp).unwrap();
    let hex = bitcoin::consensus::encode::serialize_hex(&psbt.extract_tx_unchecked_fee_rate());
    let txid = rpc("sendrawtransaction", json!([hex])).await;
    let (node_fee, vsize) = mempool_fee(txid.as_str().unwrap()).await;
    assert_eq!(node_fee, *fee);
    assert!(node_fee as f32 >= 4.0 * vsize as f32);
    mine(1).await;
    until("the block", || async { balance_of(&keys, kind).await == 0 }).await;
}

/// A sweep finds coins of the three old address types, some of them deep in the chain of
/// addresses, and the node mines what it broadcasts.
#[tokio::test]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_sweep_is_broadcast_and_mined() {
    fund_bitcoind().await;
    let mnemonic = new_mnemonic();
    let keys = Keys::of(&mnemonic);
    let regtest = bitcoin::Network::Regtest;
    let url = electrum_url();
    send(&keys.address(AccountType::Legacy, 0, 0, 0), 30_000).await;
    send(&keys.address(AccountType::Legacy, 0, 0, 25), 20_000).await;
    send(&keys.address(AccountType::Legacy, 0, 1, 99), 21_000).await;
    send(&keys.address(AccountType::Legacy, 0, 0, 130), 22_000).await;
    send(&keys.address(AccountType::WrappedSegwit, 0, 1, 3), 25_000).await;
    send(&keys.address(AccountType::Taproot, 0, 0, 1), 35_000).await;
    mine(1).await;
    let total = 153_000;
    until("the funding", || async {
        BitcoinAddressValidator::check_sweepable_balances(&mnemonic, regtest, None, &url)
            .await
            .unwrap()
            .total_balance
            == total
    })
    .await;

    let balances =
        BitcoinAddressValidator::check_sweepable_balances(&mnemonic, regtest, None, &url)
            .await
            .unwrap();
    assert_eq!(
        (
            balances.legacy_utxos_count,
            balances.p2sh_utxos_count,
            balances.taproot_utxos_count
        ),
        (4, 1, 1)
    );

    let to = node_address().await;
    let preview = BitcoinAddressValidator::prepare_sweep_transaction(
        &mnemonic,
        regtest,
        None,
        &url,
        &to,
        Some(3),
    )
    .await
    .unwrap();
    assert_eq!(preview.total_amount, total);
    let result = BitcoinAddressValidator::broadcast_sweep_transaction(
        &preview.psbt,
        &mnemonic,
        regtest,
        None,
        &url,
    )
    .await
    .unwrap();
    assert_eq!(result.amount_swept, preview.amount_after_fees);
    let (node_fee, vsize) = mempool_fee(&result.txid).await;
    assert_eq!(node_fee, result.fee_paid);
    assert!(node_fee >= 3 * vsize, "{node_fee} sats for {vsize} vB");
    mine(1).await;
    until("the block", || async {
        BitcoinAddressValidator::check_sweepable_balances(&mnemonic, regtest, None, &url)
            .await
            .unwrap()
            .total_utxos_count
            == 0
    })
    .await;
}

/// The recovery sweep of the legacy app's close outputs is a transaction the node takes.
#[tokio::test]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_legacy_recovery_sweep_is_accepted() {
    fund_bitcoind().await;
    let mnemonic = new_mnemonic();
    let keys = Keys::of(&mnemonic);
    let regtest = bitcoin::Network::Regtest;
    let url = electrum_url();
    for (path, sats) in [("m/44'/1'/0'/0/2", 31_000), ("m/49'/1'/0'/1/7", 33_000)] {
        send(&address_of(&legacy_rn_script(&keys, path)), sats).await;
    }
    mine(1).await;
    until("the funding", || async {
        BitcoinAddressValidator::scan_legacy_rn_native_segwit_recovery_funds(
            &mnemonic, regtest, &url, 20, None,
        )
        .await
        .unwrap()
        .outputs_count
            == 2
    })
    .await;

    let preview = BitcoinAddressValidator::prepare_legacy_rn_native_segwit_recovery_sweep(
        &mnemonic,
        regtest,
        &url,
        &node_address().await,
        Some(2),
        20,
        None,
    )
    .await
    .unwrap();
    assert_eq!(preview.total_amount, 64_000);
    let txid = rpc("sendrawtransaction", json!([preview.tx_hex])).await;
    assert_eq!(txid.as_str().unwrap(), preview.txid);
    let (node_fee, vsize) = mempool_fee(&preview.txid).await;
    assert_eq!(node_fee, preview.estimated_fee);
    assert!(node_fee >= 2 * vsize);
    mine(1).await;
}

/// A watcher reports a payment when it reaches the mempool and again when it is mined.
#[tokio::test]
#[ignore = "needs bitcoind and electrs from bitkit-docker"]
async fn regtest_a_watcher_reports_a_payment_and_its_block() {
    fund_bitcoind().await;
    let keys = Keys::of(&new_mnemonic());
    let kind = AccountType::Taproot;
    let events = Arc::new(Events::default());
    let id = format!("regtest-{}", keys.fingerprint());
    start_watcher(
        WatcherParams {
            watcher_id: id.clone(),
            wallet_id: "wallet".to_string(),
            extended_key: keys.account_xpub(kind, 0),
            electrum_url: electrum_url(),
            network: Some(Network::Regtest),
            account_type: Some(kind),
            gap_limit: None,
        },
        events.clone(),
    )
    .await
    .unwrap();
    let (_, at) = events.wait_for_list(0, 0, 0);

    send(&keys.address(kind, 0, 0, 0), 45_000).await;
    let (_, at) = events.wait_for_list(at, 1, 0);
    mine(1).await;
    let (event, _) = events.wait(at, "the payment in a block", |event| match event {
        WatcherEvent::TransactionsChanged {
            activities,
            balance,
            next_unused_external_address,
            ..
        } => {
            activities.len() == 1
                && activities.iter().all(is_confirmed)
                && balance.confirmed == 45_000
                && next_unused_external_address.address == keys.address(kind, 0, 0, 1)
        }
        _ => false,
    });
    assert!(matches!(event, WatcherEvent::TransactionsChanged { .. }));
    stop_watcher(&id).unwrap();
}
