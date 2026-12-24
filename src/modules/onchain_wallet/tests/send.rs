//! Sending, fee bumps and fee estimates against the fake server.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::time::Duration;

use bitcoin::hashes::Hash;
use bitcoin::{Address, Network, OutPoint, ScriptBuf, Sequence, Transaction, Txid};

use super::super::errors::OnchainWalletError;
use super::super::store::STORE_FILE_NAME;
use super::super::types::*;
use super::super::wallet::OnchainWallet;
use super::support::*;

use OnchainAddressType::{Legacy, NativeSegwit, NestedSegwit, Taproot};
use OnchainBroadcastRejection as Rejection;

const WAIT: Duration = Duration::from_secs(20);

pub(super) fn rate(sat_per_vb: u64) -> OnchainFeeRate {
    OnchainFeeRate {
        sat_per_kwu: sat_per_vb * 250,
    }
}

pub(super) fn recipient_script() -> ScriptBuf {
    ScriptBuf::new_p2wpkh(&bitcoin::WPubkeyHash::from_byte_array([0xab; 20]))
}

/// Another regtest address no wallet in these tests owns.
pub(super) fn address_of(byte: u8) -> String {
    let script = ScriptBuf::new_p2wpkh(&bitcoin::WPubkeyHash::from_byte_array([byte; 20]));
    Address::from_script(&script, Network::Regtest)
        .unwrap()
        .to_string()
}

/// A regtest address no wallet in these tests owns.
pub(super) fn recipient() -> String {
    Address::from_script(&recipient_script(), Network::Regtest)
        .unwrap()
        .to_string()
}

pub(super) fn txid(result: &OnchainSendResult) -> Txid {
    match result {
        OnchainSendResult::Accepted { txid, .. }
        | OnchainSendResult::Rejected { txid, .. }
        | OnchainSendResult::Unknown { txid, .. } => txid.parse().unwrap(),
    }
}

/// `call` at `rate`, and again at the rate a `ReplacementFeeTooLow` names, as an app
/// does: the wallet never pays more than the rate it is asked for.
pub(super) async fn at_the_rate_named<T, Fut>(
    rate: OnchainFeeRate,
    call: impl Fn(OnchainFeeRate) -> Fut,
) -> Result<T, OnchainWalletError>
where
    Fut: std::future::Future<Output = Result<T, OnchainWalletError>>,
{
    match call(rate).await {
        Err(OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu }) => {
            assert!(min_sat_per_kwu > rate.sat_per_kwu);
            call(OnchainFeeRate {
                sat_per_kwu: min_sat_per_kwu,
            })
            .await
        }
        other => other,
    }
}

pub(super) fn accepted(result: &OnchainSendResult) -> Txid {
    assert!(
        matches!(result, OnchainSendResult::Accepted { .. }),
        "{result:?}"
    );
    txid(result)
}

pub(super) fn resent(result: &OnchainRebroadcastResult) -> Txid {
    match result {
        OnchainRebroadcastResult::Accepted { txid } => txid.parse().unwrap(),
        other => panic!("not accepted: {other:?}"),
    }
}

/// Pays `sats` to a new address of the wallet in a confirmed transaction.
pub(super) async fn fund(wallet: &Arc<OnchainWallet>, chain: &FakeChain, sats: u64) -> OutPoint {
    let address = wallet.clone().new_address().await.unwrap();
    OutPoint::new(chain.receive_confirmed(&address, sats), 0)
}

/// A synced native segwit wallet with one confirmed coin per entry of `coins`.
pub(super) async fn funded(
    dir: &Path,
    chain: &Arc<FakeChain>,
    coins: &[u64],
) -> Arc<OnchainWallet> {
    let wallet = open(dir, chain);
    for sats in coins {
        fund(&wallet, chain, *sats).await;
    }
    wallet.clone().sync().await.unwrap();
    wallet
}

pub(super) async fn balance(wallet: &Arc<OnchainWallet>) -> OnchainWalletBalance {
    wallet.clone().balance().await.unwrap()
}

pub(super) async fn spendable(wallet: &Arc<OnchainWallet>) -> Vec<OnchainWalletUtxo> {
    wallet.clone().list_spendable_outputs().await.unwrap()
}

pub(super) async fn listed(wallet: &Arc<OnchainWallet>) -> Vec<String> {
    wallet
        .clone()
        .list_transactions()
        .await
        .unwrap()
        .into_iter()
        .map(|tx| tx.txid)
        .collect()
}

pub(super) async fn pending(wallet: &Arc<OnchainWallet>) -> Vec<OnchainPendingBroadcast> {
    wallet.clone().list_pending_broadcasts().await.unwrap()
}

pub(super) fn stored_rows(wallet: &OnchainWallet) -> String {
    wallet.store_for_test().query_for_test(
        "SELECT COALESCE(group_concat(state || ':' || kind || ':' || attempts, ','), '')
         FROM (SELECT * FROM broadcasts WHERE state NOT IN ('retired', 'dismissed')
               ORDER BY rowid)",
    )
}

/// Checks that `min` is 1 sat/vB above `rival_sat_per_kwu`, the rate of a transaction over
/// its weight. A node divides by the size in virtual bytes, a quarter of the weight
/// rounded up, so the rate it compares with is that or up to one percent less.
pub(super) fn assert_one_sat_per_vbyte_above(min: u64, rival_sat_per_kwu: u64) {
    let low = rival_sat_per_kwu - rival_sat_per_kwu / 100 + 248;
    assert!(
        (low..=rival_sat_per_kwu + 251).contains(&min),
        "{min} against {rival_sat_per_kwu}"
    );
}

/// The rate a `ReplacementFeeTooLow` names.
pub(super) fn named_rate<T: std::fmt::Debug>(result: Result<T, OnchainWalletError>) -> u64 {
    match result {
        Err(OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu }) => min_sat_per_kwu,
        other => panic!("{other:?}"),
    }
}

/// How many transactions the store keeps that are tracked no more and can still confirm.
pub(super) fn retired_rows(wallet: &OnchainWallet) -> u64 {
    wallet
        .store_for_test()
        .query_for_test("SELECT count(*) FROM broadcasts WHERE state IN ('retired', 'dismissed')")
        .parse()
        .unwrap()
}

/// A confirmed broadcast keeps its row, unlisted, until its block is six deep.
pub(super) async fn assert_row_ends(wallet: &Arc<OnchainWallet>, chain: &FakeChain) {
    assert!(pending(wallet).await.is_empty());
    // What lost to it is kept as long, unlisted too.
    let rows = stored_rows(wallet);
    let mut states = rows.split(',').map(|row| row.split(':').next().unwrap());
    assert_eq!(states.next(), Some("confirmed"), "{rows}");
    assert!(states.all(|state| state == "conflicted"), "{rows}");
    for _ in 0..4 {
        chain.mine();
    }
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(wallet), rows);
    chain.mine();
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(wallet), "");
    assert_eq!(retired_rows(wallet), 0);
}

pub(super) fn outpoint(utxo: &OnchainWalletUtxo) -> OnchainOutPoint {
    OnchainOutPoint {
        txid: utxo.txid.clone(),
        vout: utxo.vout,
    }
}

/// The fee of `tx`, from the transactions the server and the wallet's broadcasts hold.
pub(super) fn fee_of(chain: &FakeChain, tx: &Transaction) -> u64 {
    let broadcasts = chain.broadcasts.lock().unwrap().clone();
    let input_total: u64 = tx
        .input
        .iter()
        .map(|input| {
            let parent = chain
                .tx(input.previous_output.txid)
                .map(|tx| tx.as_ref().clone())
                .or_else(|| {
                    broadcasts
                        .iter()
                        .find(|tx| tx.compute_txid() == input.previous_output.txid)
                        .cloned()
                })
                .expect("the spent transaction is known");
            parent.output[input.previous_output.vout as usize]
                .value
                .to_sat()
        })
        .sum();
    let output_total: u64 = tx.output.iter().map(|output| output.value.to_sat()).sum();
    input_total - output_total
}

/// What `tx` pays per 1000 weight units.
pub(super) fn rate_paid(chain: &FakeChain, tx: &Transaction) -> u64 {
    fee_of(chain, tx) * 1000 / tx.weight().to_wu()
}

pub(super) fn inputs(tx: &Transaction) -> HashSet<OutPoint> {
    tx.input.iter().map(|input| input.previous_output).collect()
}

pub(super) fn pause_next_broadcast(chain: &FakeChain) -> (Receiver<()>, SyncSender<()>) {
    let (started_tx, started_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    *chain.broadcast_pause.lock().unwrap() = Some((started_tx, release_rx));
    (started_rx, release_tx)
}

pub(super) async fn wait_for(started: Receiver<()>) {
    tokio::task::spawn_blocking(move || started.recv_timeout(WAIT).unwrap())
        .await
        .unwrap();
}

/// Copies the store as it is on disk now and opens a wallet on the copy: what a process
/// that died at this point would find at its next start.
pub(super) fn open_copy_of(
    dir: &Path,
    chain: &Arc<FakeChain>,
) -> (tempfile::TempDir, Arc<OnchainWallet>) {
    let copy = tempfile::tempdir().unwrap();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), copy.path().join(entry.file_name())).unwrap();
    }
    assert!(copy.path().join(STORE_FILE_NAME).exists());
    let wallet = open(copy.path(), chain);
    (copy, wallet)
}

// ── Outcomes ────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_accepted_send_pays_the_recipient_and_keeps_the_change() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;

    let quoted = wallet
        .clone()
        .calculate_total_fee(recipient(), 40_000, rate(2), None)
        .await
        .unwrap();
    let result = wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .unwrap();
    let sent = accepted(&result);

    let tx = chain.last_broadcast();
    assert_eq!(tx.compute_txid(), sent);
    assert_eq!(chain.broadcast_count(), 1);
    assert!(chain.has_tx(sent));
    let fee = fee_of(&chain, &tx);
    assert_eq!(fee, quoted);
    assert!(tx
        .input
        .iter()
        .all(|input| input.sequence == Sequence::ENABLE_RBF_NO_LOCKTIME));
    assert!(tx
        .input
        .iter()
        .all(|input| !input.witness.is_empty() || !input.script_sig.is_empty()));
    assert_eq!(tx.output.len(), 2);
    let payment = tx
        .output
        .iter()
        .find(|output| output.script_pubkey == recipient_script())
        .unwrap();
    assert_eq!(payment.value.to_sat(), 40_000);
    let paid = rate_paid(&chain, &tx);
    assert!((500..=520).contains(&paid), "{paid}");

    // The change is the wallet's own, so it is spendable before it confirms.
    let balance = balance(&wallet).await;
    assert_eq!(balance.total_sats, 100_000 - 40_000 - fee);
    assert_eq!(balance.spendable_sats, balance.total_sats);
    assert_eq!(balance.trusted_pending_sats, balance.total_sats);
    assert!(listed(&wallet).await.contains(&sent.to_string()));
    assert_eq!(listed(&wallet).await.len(), 2);
    assert_eq!(wallet.held_for_test(), (0, 0));

    let rows = pending(&wallet).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].txid, sent.to_string());
    assert_eq!(rows[0].state, OnchainBroadcastState::Accepted);
    assert_eq!(rows[0].kind, OnchainBroadcastKind::Send);
    assert_eq!((rows[0].fee_sats, rows[0].attempts), (fee, 1));
    assert_eq!(stored_rows(&wallet), "accepted:send:1");

    // Everything is in the store: a new wallet on it knows the send without a sync.
    wallet.clone().stop().await.unwrap();
    let reopened = open(dir.path(), &chain);
    assert_eq!(self::balance(&reopened).await, balance);
    assert!(listed(&reopened).await.contains(&sent.to_string()));
    assert_eq!(pending(&reopened).await, rows);

    // Confirmed, the row has done its work.
    chain.confirm(sent);
    reopened.clone().sync().await.unwrap();
    assert!(pending(&reopened).await.is_empty());
    assert_row_ends(&reopened, &chain).await;
    assert_eq!(self::balance(&reopened).await.confirmed_sats, 60_000 - fee);
}

#[tokio::test]
async fn a_rejected_send_leaves_nothing_behind() {
    for reason in [
        Rejection::FeeTooLow,
        Rejection::Conflict,
        Rejection::MissingInputs,
        Rejection::TooLongMempoolChain,
        Rejection::Policy,
        Rejection::Invalid,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded(dir.path(), &chain, &[100_000, 50_000]).await;
        let before = balance(&wallet).await;
        let coins_before = spendable(&wallet).await;

        chain.plan_broadcasts(&[FakeBroadcast::Reject(reason)]);
        let result = wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap();
        let refused = chain.last_broadcast();
        assert_eq!(
            result,
            OnchainSendResult::Rejected {
                txid: refused.compute_txid().to_string(),
                reason,
            }
        );

        assert_eq!(balance(&wallet).await, before);
        assert_eq!(spendable(&wallet).await, coins_before);
        assert_eq!(listed(&wallet).await.len(), 2);
        assert!(pending(&wallet).await.is_empty());
        assert_eq!(stored_rows(&wallet), "");
        assert_eq!(wallet.held_for_test(), (0, 0));

        // The same coins pay the next send.
        let result = wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(3), None)
            .await
            .unwrap();
        let sent = accepted(&result);
        assert_ne!(sent, refused.compute_txid());
        assert_eq!(pending(&wallet).await.len(), 1);

        // And a restart agrees: the refused transaction is not back.
        wallet.clone().stop().await.unwrap();
        let reopened = open(dir.path(), &chain);
        let known = listed(&reopened).await;
        assert!(known.contains(&sent.to_string()));
        assert!(!known.contains(&refused.compute_txid().to_string()));
    }
}

#[tokio::test]
async fn a_transaction_the_server_refused_can_be_sent_when_it_is_built_again() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let before = balance(&wallet).await;

    // One coin into one output: the second build is the first transaction again.
    chain.plan_broadcasts(&[
        FakeBroadcast::Reject(Rejection::FeeTooLow),
        FakeBroadcast::Lose,
    ]);
    let send = || {
        wallet
            .clone()
            .send_all_to_address(recipient(), rate(2), None)
    };
    let first = send().await.unwrap();
    assert!(matches!(first, OnchainSendResult::Rejected { .. }));
    assert_eq!(balance(&wallet).await, before);

    let second = send().await.unwrap();
    assert!(matches!(second, OnchainSendResult::Unknown { .. }));
    assert_eq!(txid(&second), txid(&first));
    assert_eq!(balance(&wallet).await.total_sats, 0);
    assert_eq!(stored_rows(&wallet), "unknown:send_all:1");

    // Lost, dropped by a sync, and built a third time.
    wallet.set_eviction_grace_for_test(0);
    wallet.clone().sync().await.unwrap();
    assert_eq!(balance(&wallet).await, before);
    assert_eq!(stored_rows(&wallet), "dropped:send_all:1");
    // A node may still hold the dropped one, so the third has to replace it: at the rate
    // of the others it is refused with the rate that would do, and at that rate it is
    // another transaction, at a higher fee, and the same payment.
    let min_sat_per_kwu = match send().await {
        Err(OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu }) => min_sat_per_kwu,
        other => panic!("{other:?}"),
    };
    let third = wallet
        .clone()
        .send_all_to_address(
            recipient(),
            OnchainFeeRate {
                sat_per_kwu: min_sat_per_kwu,
            },
            None,
        )
        .await
        .unwrap();
    let third_txid = accepted(&third);
    assert_ne!(third_txid, txid(&first));
    let replacement = chain.tx(third_txid).unwrap();
    let dropped = chain.broadcasts.lock().unwrap()[0].clone();
    assert_eq!(inputs(&replacement), inputs(&dropped));
    assert!(fee_of(&chain, &replacement) > fee_of(&chain, &dropped));
    assert_eq!(wallet.held_for_test(), (0, 0));
    assert_eq!(chain.broadcast_count(), 3);
    // The dropped one is tracked no more, and kept: it can still confirm.
    assert_eq!(stored_rows(&wallet), "accepted:send_all:1");
    assert_eq!(retired_rows(&wallet), 1);
    assert_eq!(
        wallet
            .clone()
            .rebroadcast_transaction(txid(&first).to_string())
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );

    // It is still there after a sync and a restart.
    wallet.clone().sync().await.unwrap();
    wallet.clone().stop().await.unwrap();
    let reopened = open(dir.path(), &chain);
    assert!(listed(&reopened).await.contains(&third_txid.to_string()));
    assert_eq!(balance(&reopened).await.total_sats, 0);
}

#[tokio::test]
async fn an_unknown_outcome_keeps_the_transaction_and_its_coins() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;

    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let result = wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .unwrap();
    let sent = chain.last_broadcast();
    assert_eq!(
        result,
        OnchainSendResult::Unknown {
            txid: sent.compute_txid().to_string(),
            fee_sats: fee_of(&chain, &sent),
        }
    );
    assert!(!chain.has_tx(sent.compute_txid()));

    // Listed, and the coin it spends is not offered again.
    let fee = fee_of(&chain, &sent);
    assert_eq!(listed(&wallet).await.len(), 2);
    assert_eq!(balance(&wallet).await.total_sats, 60_000 - fee);
    let coins = spendable(&wallet).await;
    assert_eq!(coins.len(), 1);
    assert_eq!(coins[0].txid, sent.compute_txid().to_string());
    assert_eq!(stored_rows(&wallet), "unknown:send:1");
    let rows = pending(&wallet).await;
    assert_eq!(rows[0].state, OnchainBroadcastState::Unknown);

    // A restart finds it as it was.
    wallet.clone().stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    assert_eq!(pending(&wallet).await, rows);
    assert_eq!(balance(&wallet).await.total_sats, 60_000 - fee);

    // The retry hands over the very same transaction.
    let again = wallet
        .clone()
        .rebroadcast_transaction(sent.compute_txid().to_string())
        .await
        .unwrap();
    assert_eq!(resent(&again), sent.compute_txid());
    assert_eq!(chain.broadcast_count(), 2);
    assert_eq!(chain.last_broadcast(), sent);
    assert_eq!(stored_rows(&wallet), "accepted:send:2");
    assert_eq!(balance(&wallet).await.total_sats, 60_000 - fee);
}

#[tokio::test]
async fn a_sync_settles_an_unknown_send_that_arrived() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;

    chain.plan_broadcasts(&[FakeBroadcast::AcceptAndLoseReply]);
    let result = wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .unwrap();
    assert!(matches!(result, OnchainSendResult::Unknown { .. }));
    let sent = txid(&result);
    assert_eq!(stored_rows(&wallet), "unknown:send:1");

    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    assert!(listed(&wallet).await.contains(&sent.to_string()));

    chain.confirm(sent);
    wallet.clone().sync().await.unwrap();
    assert_row_ends(&wallet, &chain).await;
    let transactions = wallet.clone().list_transactions().await.unwrap();
    let confirmed = transactions
        .iter()
        .find(|tx| tx.txid == sent.to_string())
        .unwrap();
    assert!(confirmed.is_confirmed);
}

#[tokio::test]
async fn a_sync_settles_an_unknown_send_that_confirmed_before_it_was_seen() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;

    chain.plan_broadcasts(&[FakeBroadcast::AcceptAndLoseReply]);
    let result = wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .unwrap();
    let sent = txid(&result);
    chain.confirm(sent);
    wallet.clone().sync().await.unwrap();
    assert_row_ends(&wallet, &chain).await;
    assert_eq!(
        balance(&wallet).await.confirmed_sats,
        60_000 - fee_of(&chain, &chain.last_broadcast())
    );
}

#[tokio::test]
async fn a_sync_settles_an_unknown_send_that_never_arrived() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let before = balance(&wallet).await;

    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let result = wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .unwrap();
    let sent = txid(&result);

    // Right after the broadcast the server's history is not believed yet.
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "unknown:send:1");
    assert!(listed(&wallet).await.contains(&sent.to_string()));
    assert_eq!(*chain.lookups.lock().unwrap(), vec![sent]);

    // Later it is, once the server also says it does not have the transaction.
    wallet.set_eviction_grace_for_test(0);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    assert_eq!(
        pending(&wallet).await[0].state,
        OnchainBroadcastState::Dropped
    );
    assert!(!listed(&wallet).await.contains(&sent.to_string()));
    assert_eq!(balance(&wallet).await, before);
    assert_eq!(spendable(&wallet).await.len(), 1);

    // The coin pays again, and a restart does not bring the lost transaction back.
    wallet.clone().stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    assert_eq!(balance(&wallet).await, before);
    assert_eq!(
        pending(&wallet).await[0].state,
        OnchainBroadcastState::Dropped
    );
    let result = wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(4), None)
        .await
        .unwrap();
    accepted(&result);
}

#[tokio::test]
async fn a_sync_keeps_a_send_the_server_still_has_or_cannot_tell_about() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);

    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let result = wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .unwrap();
    let sent = txid(&result);

    // The history lacks it, but the server has the transaction: its index is behind.
    chain.lookup_says_known.store(true, Ordering::SeqCst);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "unknown:send:1");
    assert!(listed(&wallet).await.contains(&sent.to_string()));

    // The server does not answer the question.
    chain.lookup_says_known.store(false, Ordering::SeqCst);
    *chain.lookup_failure.lock().unwrap() = Some(OnchainWalletError::Timeout);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "unknown:send:1");
    assert!(listed(&wallet).await.contains(&sent.to_string()));

    *chain.lookup_failure.lock().unwrap() = None;
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
}

#[tokio::test]
async fn a_sync_drops_an_accepted_send_only_when_the_server_lost_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let before = balance(&wallet).await;
    let result = wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .unwrap();
    let sent = accepted(&result);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send:1");

    // The mempool dropped it, as a full one does with a low fee.
    chain.drop_tx(sent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    wallet.set_eviction_grace_for_test(0);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    assert_eq!(balance(&wallet).await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sync_during_a_broadcast_does_not_drop_the_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);

    let (started, release) = pause_next_broadcast(&chain);
    let send = tokio::spawn(
        wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None),
    );
    wait_for(started).await;

    // The transaction is stored and the server does not have it yet. Reads do not wait for
    // the broadcast, and a sync leaves the transaction alone.
    assert_eq!(stored_rows(&wallet), "unknown:send:1");
    let sent = chain.last_broadcast().compute_txid();
    tokio::time::timeout(WAIT, wallet.clone().sync())
        .await
        .expect("the sync waited for the broadcast")
        .unwrap();
    assert!(listed(&wallet).await.contains(&sent.to_string()));
    assert_eq!(spendable(&wallet).await.len(), 1);

    release.send(()).unwrap();
    assert_eq!(accepted(&send.await.unwrap().unwrap()), sent);
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
}

#[tokio::test]
async fn a_rebroadcast_refusal_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    chain.plan_broadcasts(&[
        FakeBroadcast::Lose,
        FakeBroadcast::Reject(Rejection::MissingInputs),
        FakeBroadcast::Lose,
    ]);
    let result = wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .unwrap();
    let sent = txid(&result);
    let after_send = balance(&wallet).await;

    let refused = wallet
        .clone()
        .rebroadcast_transaction(sent.to_string())
        .await
        .unwrap();
    assert_eq!(
        refused,
        OnchainRebroadcastResult::Refused {
            txid: sent.to_string(),
            reason: Rejection::MissingInputs
        }
    );
    assert_eq!(stored_rows(&wallet), "unknown:send:2");
    assert_eq!(balance(&wallet).await, after_send);

    let lost = wallet
        .clone()
        .rebroadcast_transaction(sent.to_string())
        .await
        .unwrap();
    assert!(matches!(lost, OnchainRebroadcastResult::Unknown { .. }));
    assert_eq!(stored_rows(&wallet), "unknown:send:3");
}

#[tokio::test]
async fn rebroadcast_checks_what_it_is_asked_to_send() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let funding = spendable(&wallet).await[0].txid.clone();

    let unknown = Txid::from_byte_array([7; 32]).to_string();
    for (txid, error) in [
        ("nonsense".to_string(), None),
        (unknown, Some(OnchainWalletError::TransactionNotFound)),
        (
            funding,
            Some(OnchainWalletError::TransactionAlreadyConfirmed),
        ),
    ] {
        let result = wallet.clone().rebroadcast_transaction(txid).await;
        match error {
            Some(error) => assert_eq!(result, Err(error)),
            None => assert!(matches!(
                result,
                Err(OnchainWalletError::InvalidInput { .. })
            )),
        }
    }
    assert_eq!(chain.broadcast_count(), 0);

    // A pending payment to the wallet can be handed to the server again too.
    let address = wallet.clone().new_address().await.unwrap();
    let incoming = chain.receive(&address, 5_000);
    wallet.clone().sync().await.unwrap();
    let result = wallet
        .clone()
        .rebroadcast_transaction(incoming.to_string())
        .await
        .unwrap();
    assert_eq!(resent(&result), incoming);
    assert_eq!(stored_rows(&wallet), "");
}

// ── Crash points ────────────────────────────────────────────────────────

#[tokio::test]
async fn a_failed_store_write_stops_the_send_before_the_network() {
    for fail_at_commit in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded(dir.path(), &chain, &[100_000]).await;
        let before = balance(&wallet).await;
        let store = wallet.store_for_test();

        if fail_at_commit {
            store.fail_commits(true);
        } else {
            store.fail_writes(true);
        }
        let result = wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await;
        assert!(
            matches!(result, Err(OnchainWalletError::Persistence { .. })),
            "{result:?}"
        );
        assert_eq!(chain.broadcast_count(), 0);
        assert_eq!(balance(&wallet).await, before);
        assert_eq!(listed(&wallet).await.len(), 1);
        assert!(pending(&wallet).await.is_empty());
        assert_eq!(wallet.held_for_test(), (0, 0));
        assert_eq!(stored_rows(&wallet), "");

        // The store works again: the coin pays, and nothing of the failed send is kept.
        store.fail_commits(false);
        store.fail_writes(false);
        let result = wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap();
        let sent = accepted(&result);
        assert_eq!(stored_rows(&wallet), "accepted:send:1");
        drop(store);
        wallet.clone().stop().await.unwrap();
        let reopened = open(dir.path(), &chain);
        assert_eq!(listed(&reopened).await.len(), 2);
        assert!(listed(&reopened).await.contains(&sent.to_string()));
        assert_eq!(pending(&reopened).await.len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_during_the_broadcast_finds_the_transaction_at_the_next_start() {
    // Whether the transaction reached the server before the process died.
    for arrived in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded(dir.path(), &chain, &[100_000]).await;
        let before = balance(&wallet).await;

        let (started, release) = pause_next_broadcast(&chain);
        let send = tokio::spawn(
            wallet
                .clone()
                .send_to_address(recipient(), 40_000, rate(2), None),
        );
        wait_for(started).await;
        let sent = chain.last_broadcast();

        // The process dies here: the server may or may not have the transaction.
        let (_copy, crashed) = open_copy_of(dir.path(), &chain);
        release.send(()).unwrap();
        send.await.unwrap().unwrap();
        if !arrived {
            chain.drop_tx(sent.compute_txid());
        }

        assert_eq!(stored_rows(&crashed), "unknown:send:1");
        assert!(listed(&crashed)
            .await
            .contains(&sent.compute_txid().to_string()));
        assert_eq!(
            balance(&crashed).await.total_sats,
            60_000 - fee_of(&chain, &sent)
        );
        assert_eq!(
            pending(&crashed).await[0].state,
            OnchainBroadcastState::Unknown
        );

        crashed.set_eviction_grace_for_test(0);
        crashed.clone().sync().await.unwrap();
        if arrived {
            assert_eq!(stored_rows(&crashed), "accepted:send:1");
            assert!(listed(&crashed)
                .await
                .contains(&sent.compute_txid().to_string()));
        } else {
            assert_eq!(stored_rows(&crashed), "dropped:send:1");
            assert_eq!(balance(&crashed).await, before);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_before_the_outcome_is_stored_is_settled_by_a_sync() {
    for reply in [
        FakeBroadcast::Accept,
        FakeBroadcast::Reject(Rejection::FeeTooLow),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded(dir.path(), &chain, &[100_000]).await;
        let before = balance(&wallet).await;
        let store = wallet.store_for_test();

        chain.plan_broadcasts(&[reply]);
        let (started, release) = pause_next_broadcast(&chain);
        let send = tokio::spawn(
            wallet
                .clone()
                .send_to_address(recipient(), 40_000, rate(2), None),
        );
        wait_for(started).await;
        // The server answers, and the store cannot take the answer.
        store.fail_writes(true);
        release.send(()).unwrap();
        let result = send.await.unwrap().unwrap();
        let sent = txid(&result);

        match reply {
            FakeBroadcast::Accept => {
                accepted(&result);
                assert_eq!(
                    pending(&wallet).await[0].state,
                    OnchainBroadcastState::Accepted
                );
            }
            // A refusal the wallet could not store is not passed on as one: after a
            // restart the transaction would be back.
            _ => {
                assert!(matches!(result, OnchainSendResult::Unknown { .. }));
                assert_ne!(balance(&wallet).await, before);
                assert_eq!(
                    pending(&wallet).await[0].state,
                    OnchainBroadcastState::Unknown
                );
                assert!(listed(&wallet).await.contains(&sent.to_string()));
            }
        }
        // The store still says "unknown", which is what a restart would read.
        assert_eq!(stored_rows(&wallet), "unknown:send:1");
        let (_copy, crashed) = open_copy_of(dir.path(), &chain);
        assert_eq!(stored_rows(&crashed), "unknown:send:1");
        assert!(listed(&crashed).await.contains(&sent.to_string()));

        crashed.set_eviction_grace_for_test(0);
        crashed.clone().sync().await.unwrap();
        match reply {
            FakeBroadcast::Accept => assert_eq!(stored_rows(&crashed), "accepted:send:1"),
            _ => {
                assert_eq!(stored_rows(&crashed), "dropped:send:1");
                assert_eq!(balance(&crashed).await, before);
            }
        }

        // Without a crash a sync settles it the same way.
        store.fail_writes(false);
        wallet.set_eviction_grace_for_test(0);
        wallet.clone().sync().await.unwrap();
        match reply {
            FakeBroadcast::Accept => assert_eq!(stored_rows(&wallet), "accepted:send:1"),
            _ => {
                assert_eq!(stored_rows(&wallet), "dropped:send:1");
                assert_eq!(balance(&wallet).await, before);
            }
        }
        drop(store);
        wallet.clone().stop().await.unwrap();
        let reopened = open(dir.path(), &chain);
        assert_eq!(
            listed(&reopened).await.contains(&sent.to_string()),
            reply == FakeBroadcast::Accept
        );
    }
}

#[tokio::test]
async fn a_panic_while_sending_leaves_the_outcome_unknown_and_the_wallet_usable() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    chain.plan_broadcasts(&[FakeBroadcast::Panic]);
    let result = wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .unwrap();
    assert!(matches!(result, OnchainSendResult::Unknown { .. }));
    assert_eq!(stored_rows(&wallet), "unknown:send:1");
    let again = wallet
        .clone()
        .rebroadcast_transaction(txid(&result).to_string())
        .await
        .unwrap();
    resent(&again);
}

#[tokio::test]
async fn a_send_to_a_stopped_wallet_fails_and_a_stop_during_a_broadcast_keeps_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .unwrap();
    wallet.clone().stop().await.unwrap();
    assert_eq!(
        wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await,
        Err(OnchainWalletError::WalletStopped)
    );
    assert_eq!(
        prepared.clone().broadcast().await,
        Err(OnchainWalletError::WalletStopped)
    );
    assert_eq!(
        wallet.clone().estimate_fee_rates(vec![1]).await,
        Err(OnchainWalletError::WalletStopped)
    );
    assert_eq!(chain.broadcast_count(), 0);
    drop(prepared);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_during_a_broadcast_keeps_the_stored_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let (started, release) = pause_next_broadcast(&chain);
    let send = tokio::spawn(
        wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None),
    );
    wait_for(started).await;
    wallet.clone().stop().await.unwrap();
    release.send(()).unwrap();
    let sent = accepted(&send.await.unwrap().unwrap());

    let reopened = open(dir.path(), &chain);
    assert_eq!(stored_rows(&reopened), "unknown:send:1");
    reopened.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&reopened), "accepted:send:1");
    assert!(listed(&reopened).await.contains(&sent.to_string()));
}

// ── The connection ──────────────────────────────────────────────────────

#[tokio::test]
async fn an_unreachable_server_fails_the_send_with_nothing_stored() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let before = balance(&wallet).await;
    let unreachable = OnchainWalletError::Connection {
        reason: "unreachable".into(),
    };

    // The kept connection is dead, and so is a new one.
    chain
        .ping_failures
        .lock()
        .unwrap()
        .extend([Some(unreachable.clone()), Some(OnchainWalletError::Timeout)]);
    let result = wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await;
    assert_eq!(result, Err(OnchainWalletError::Timeout));
    assert_eq!(chain.broadcast_count(), 0);
    assert_eq!(balance(&wallet).await, before);
    assert_eq!(wallet.held_for_test(), (0, 0));
    assert_eq!(stored_rows(&wallet), "");
    assert_eq!(listed(&wallet).await.len(), 1);

    // No connection can be opened at all.
    *chain.connect_failure.lock().unwrap() = Some(unreachable.clone());
    let result = wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await;
    assert_eq!(result, Err(unreachable.clone()));
    assert_eq!(wallet.held_for_test(), (0, 0));
    *chain.connect_failure.lock().unwrap() = None;

    // A server that does not answer in time is not asked a second time: the send would
    // take a second round of timeouts to fail.
    wallet.clone().sync().await.unwrap();
    let connects = chain.connects.load(Ordering::SeqCst);
    let pings = chain.pings.load(Ordering::SeqCst);
    chain
        .ping_failures
        .lock()
        .unwrap()
        .push_back(Some(OnchainWalletError::Timeout));
    let result = wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await;
    assert_eq!(result, Err(OnchainWalletError::Timeout));
    assert_eq!(chain.pings.load(Ordering::SeqCst), pings + 1);
    assert_eq!(chain.connects.load(Ordering::SeqCst), connects);
    assert_eq!(chain.broadcast_count(), 0);
    assert_eq!(wallet.held_for_test(), (0, 0));
    assert_eq!(stored_rows(&wallet), "");

    // A dead kept connection alone is replaced, and the send goes out.
    wallet.clone().sync().await.unwrap();
    let connects = chain.connects.load(Ordering::SeqCst);
    chain
        .ping_failures
        .lock()
        .unwrap()
        .push_back(Some(unreachable));
    let result = wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .unwrap();
    accepted(&result);
    assert_eq!(chain.connects.load(Ordering::SeqCst), connects + 1);
}

// ── Validation ──────────────────────────────────────────────────────────

#[tokio::test]
async fn sends_are_checked_before_anything_is_built() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let send = |address: &str, amount: u64, fee_rate: OnchainFeeRate| {
        wallet
            .clone()
            .send_to_address(address.to_string(), amount, fee_rate, None)
    };
    let mainnet = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";

    assert_eq!(
        send("not an address", 40_000, rate(2)).await,
        Err(OnchainWalletError::InvalidAddress)
    );
    assert_eq!(
        send(mainnet, 40_000, rate(2)).await,
        Err(OnchainWalletError::AddressNetworkMismatch)
    );
    assert_eq!(
        send(&recipient(), 0, rate(2)).await,
        Err(OnchainWalletError::ZeroAmount)
    );
    assert_eq!(
        send(&recipient(), 293, rate(2)).await,
        Err(OnchainWalletError::AmountBelowDust { min_sats: 294 })
    );
    assert_eq!(
        send(&recipient(), 40_000, OnchainFeeRate { sat_per_kwu: 249 }).await,
        Err(OnchainWalletError::FeeRateTooLow {
            min_sat_per_kwu: 250
        })
    );
    assert_eq!(
        send(
            &recipient(),
            40_000,
            OnchainFeeRate {
                sat_per_kwu: 1_250_001
            }
        )
        .await,
        Err(OnchainWalletError::FeeRateTooHigh {
            max_sat_per_kwu: 1_250_000
        })
    );
    // More than the wallet has, and all it has with nothing left for the fee.
    for amount in [100_001, 100_000, 99_950, u64::MAX] {
        assert_eq!(
            send(&recipient(), amount, rate(2)).await,
            Err(OnchainWalletError::InsufficientFunds),
            "{amount}"
        );
    }
    // The same checks guard the other entry points.
    assert_eq!(
        wallet
            .clone()
            .send_all_to_address(mainnet.into(), rate(2), None)
            .await,
        Err(OnchainWalletError::AddressNetworkMismatch)
    );
    assert_eq!(
        wallet
            .clone()
            .calculate_total_fee(recipient(), 0, rate(2), None)
            .await,
        Err(OnchainWalletError::ZeroAmount)
    );
    assert_eq!(
        wallet
            .clone()
            .calculate_send_all_fee(recipient(), OnchainFeeRate { sat_per_kwu: 0 }, None)
            .await,
        Err(OnchainWalletError::FeeRateTooLow {
            min_sat_per_kwu: 250
        })
    );
    assert!(wallet
        .clone()
        .prepare_send_to_address("x".into(), 1_000, rate(2), None)
        .await
        .is_err());

    // Nothing was built, held, stored or sent.
    assert_eq!(chain.broadcast_count(), 0);
    assert_eq!(wallet.held_for_test(), (0, 0));
    assert_eq!(stored_rows(&wallet), "");
    assert_eq!(balance(&wallet).await.spendable_sats, 100_000);
}

#[tokio::test]
async fn chosen_outputs_are_spent_exactly_and_checked() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 60_000, 30_000]).await;
    let coins = spendable(&wallet).await;
    let small = coins.iter().find(|coin| coin.value_sats == 30_000).unwrap();
    let middle = coins.iter().find(|coin| coin.value_sats == 60_000).unwrap();

    let send = |utxos: Vec<OnchainOutPoint>, amount: u64| {
        wallet
            .clone()
            .send_to_address(recipient(), amount, rate(2), Some(utxos))
    };
    assert!(matches!(
        send(Vec::new(), 10_000).await,
        Err(OnchainWalletError::InvalidInput { .. })
    ));
    assert!(matches!(
        send(vec![outpoint(small), outpoint(small)], 10_000).await,
        Err(OnchainWalletError::InvalidInput { .. })
    ));
    assert!(matches!(
        send(
            vec![OnchainOutPoint {
                txid: "zz".into(),
                vout: 0
            }],
            10_000
        )
        .await,
        Err(OnchainWalletError::InvalidInput { .. })
    ));
    let unknown = OnchainOutPoint {
        txid: Txid::from_byte_array([9; 32]).to_string(),
        vout: 0,
    };
    assert_eq!(
        send(vec![unknown], 10_000).await,
        Err(OnchainWalletError::UtxoNotSpendable)
    );
    let wrong_vout = OnchainOutPoint {
        txid: small.txid.clone(),
        vout: 5,
    };
    assert_eq!(
        send(vec![wrong_vout], 10_000).await,
        Err(OnchainWalletError::UtxoNotSpendable)
    );
    // The chosen coins must cover the amount; the others are not touched.
    assert_eq!(
        send(vec![outpoint(small)], 40_000).await,
        Err(OnchainWalletError::InsufficientFunds)
    );
    assert_eq!(chain.broadcast_count(), 0);
    assert_eq!(wallet.held_for_test(), (0, 0));

    // Both chosen coins are spent, though one would do.
    let result = send(vec![outpoint(small), outpoint(middle)], 10_000)
        .await
        .unwrap();
    accepted(&result);
    let tx = chain.last_broadcast();
    let expected: HashSet<OutPoint> = [small, middle]
        .iter()
        .map(|coin| OutPoint::new(coin.txid.parse().unwrap(), coin.vout))
        .collect();
    assert_eq!(inputs(&tx), expected);
    let change = tx
        .output
        .iter()
        .find(|output| output.script_pubkey != recipient_script())
        .unwrap();
    assert_eq!(change.value.to_sat(), 90_000 - 10_000 - fee_of(&chain, &tx));

    // A spent coin cannot be chosen again.
    assert_eq!(
        send(vec![outpoint(small)], 10_000).await,
        Err(OnchainWalletError::UtxoNotSpendable)
    );
}

#[tokio::test]
async fn unconfirmed_coins_of_others_are_spent_only_when_the_wallet_counts_them() {
    for include in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let mut config = config(NativeSegwit);
        config.include_untrusted_pending_in_spendable = include;
        let wallet = open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, config).unwrap();
        let address = wallet.clone().new_address().await.unwrap();
        let incoming = chain.receive(&address, 50_000);
        wallet.clone().sync().await.unwrap();

        let balance = balance(&wallet).await;
        assert_eq!(balance.untrusted_pending_sats, 50_000);
        assert_eq!(balance.spendable_sats, if include { 50_000 } else { 0 });
        assert_eq!(spendable(&wallet).await.len(), usize::from(include));

        let chosen = Some(vec![OnchainOutPoint {
            txid: incoming.to_string(),
            vout: 0,
        }]);
        let auto = wallet
            .clone()
            .send_to_address(recipient(), 20_000, rate(2), None)
            .await;
        if include {
            accepted(&auto.unwrap());
        } else {
            assert_eq!(auto, Err(OnchainWalletError::InsufficientFunds));
            assert_eq!(
                wallet
                    .clone()
                    .send_to_address(recipient(), 20_000, rate(2), chosen)
                    .await,
                Err(OnchainWalletError::UtxoNotSpendable)
            );
            assert_eq!(
                wallet
                    .clone()
                    .send_all_to_address(recipient(), rate(2), None)
                    .await,
                Err(OnchainWalletError::NoSpendableOutputs)
            );
        }
    }
}

#[tokio::test]
async fn an_immature_coinbase_output_is_not_spent() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    let script = address
        .parse::<Address<_>>()
        .unwrap()
        .assume_checked()
        .script_pubkey();
    let coinbase = Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![bitcoin::TxIn {
            previous_output: OutPoint::null(),
            ..Default::default()
        }],
        output: vec![bitcoin::TxOut {
            value: bitcoin::Amount::from_sat(5_000_000),
            script_pubkey: script,
        }],
    };
    let mined = chain.add_tx(coinbase);
    chain.confirm(mined);
    wallet.clone().sync().await.unwrap();
    assert_eq!(balance(&wallet).await.immature_sats, 5_000_000);
    assert_eq!(balance(&wallet).await.spendable_sats, 0);
    assert!(spendable(&wallet).await.is_empty());
    assert_eq!(
        wallet
            .clone()
            .send_to_address(recipient(), 20_000, rate(2), None)
            .await,
        Err(OnchainWalletError::InsufficientFunds)
    );
    assert_eq!(
        wallet
            .clone()
            .send_to_address(
                recipient(),
                20_000,
                rate(2),
                Some(vec![OnchainOutPoint {
                    txid: mined.to_string(),
                    vout: 0
                }])
            )
            .await,
        Err(OnchainWalletError::UtxoNotSpendable)
    );

    // 100 blocks deep it is money.
    for _ in 0..99 {
        chain.mine();
    }
    wallet.clone().sync().await.unwrap();
    assert_eq!(balance(&wallet).await.spendable_sats, 5_000_000);
    let result = wallet
        .clone()
        .send_to_address(recipient(), 20_000, rate(2), None)
        .await
        .unwrap();
    accepted(&result);
}

// ── Send all ────────────────────────────────────────────────────────────

#[tokio::test]
async fn send_all_spends_every_account_into_one_output() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let mut config = config(NativeSegwit);
    config.address_types_to_monitor = vec![Legacy, NestedSegwit, Taproot];
    let wallet = open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, config).unwrap();
    let mut total = 0;
    for (address_type, sats) in [
        (NativeSegwit, 40_000),
        (Legacy, 30_000),
        (NestedSegwit, 20_000),
        (Taproot, 10_000),
    ] {
        let address = wallet
            .clone()
            .new_address_for_type(address_type)
            .await
            .unwrap();
        chain.receive_confirmed(&address, sats);
        total += sats;
    }
    wallet.clone().sync().await.unwrap();
    assert_eq!(balance(&wallet).await.spendable_sats, total);

    let quoted = wallet
        .clone()
        .calculate_send_all_fee(recipient(), rate(3), None)
        .await
        .unwrap();
    // An amount the balance covers only without its fee is a send of everything.
    assert_eq!(
        wallet
            .clone()
            .calculate_total_fee(recipient(), total, rate(3), None)
            .await,
        Ok(quoted)
    );
    assert_eq!(
        wallet
            .clone()
            .calculate_total_fee(recipient(), total + 1, rate(3), None)
            .await,
        Err(OnchainWalletError::InsufficientFunds)
    );
    assert_eq!(wallet.held_for_test(), (0, 0));

    let result = wallet
        .clone()
        .send_all_to_address(recipient(), rate(3), None)
        .await
        .unwrap();
    accepted(&result);
    let tx = chain.last_broadcast();
    assert_eq!(tx.input.len(), 4);
    assert_eq!(tx.output.len(), 1);
    assert_eq!(tx.output[0].script_pubkey, recipient_script());
    let fee = fee_of(&chain, &tx);
    assert_eq!(fee, quoted);
    assert_eq!(tx.output[0].value.to_sat(), total - fee);
    // Every input type is signed: a legacy one in its script, the others in a witness.
    assert!(tx
        .input
        .iter()
        .all(|input| !input.witness.is_empty() || !input.script_sig.is_empty()));
    assert_eq!(
        tx.input
            .iter()
            .filter(|input| input.witness.is_empty())
            .count(),
        1
    );
    let paid = rate_paid(&chain, &tx);
    assert!((750..=790).contains(&paid), "{paid}");

    assert_eq!(balance(&wallet).await, OnchainWalletBalance::default());
    assert_eq!(stored_rows(&wallet), "accepted:send_all:1");
}

#[tokio::test]
async fn send_all_needs_coins_worth_more_than_the_fee() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        wallet
            .clone()
            .send_all_to_address(recipient(), rate(2), None)
            .await,
        Err(OnchainWalletError::NoSpendableOutputs)
    );
    assert_eq!(
        wallet
            .clone()
            .calculate_send_all_fee(recipient(), rate(2), None)
            .await,
        Err(OnchainWalletError::NoSpendableOutputs)
    );

    fund(&wallet, &chain, 600).await;
    wallet.clone().sync().await.unwrap();
    // At 10 sat/vB the coin costs 680 sats to spend and holds 600.
    assert_eq!(
        wallet
            .clone()
            .send_all_to_address(recipient(), rate(10), None)
            .await,
        Err(OnchainWalletError::UneconomicalOutputs)
    );
    // At 4 sat/vB it is worth 328 after its own fee, and less than the transaction's.
    assert_eq!(
        wallet
            .clone()
            .quote_send_all(recipient(), rate(4), None)
            .await,
        Err(OnchainWalletError::UneconomicalOutputs)
    );
    assert_eq!(wallet.held_for_test(), (0, 0));
    assert_eq!(chain.broadcast_count(), 0);
    let result = wallet
        .clone()
        .send_all_to_address(recipient(), rate(1), None)
        .await
        .unwrap();
    accepted(&result);
}

// ── Coin selection ──────────────────────────────────────────────────────

/// The wallet of synonymdev/bitkit-android#843: 18 small coins, 88,900 sats.
const FRAGMENTED: [u64; 18] = [
    2_000, 3_500, 4_200, 5_000, 6_100, 7_800, 2_500, 3_000, 8_900, 4_500, 2_100, 5_500, 3_200,
    6_700, 9_100, 4_800, 2_700, 7_300,
];

#[tokio::test]
async fn a_fragmented_wallet_pays_at_every_fee_rate_its_coins_can_carry() {
    for sat_per_vb in [1, 2, 5, 10, 20] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded(dir.path(), &chain, &FRAGMENTED).await;

        for algorithm in [
            OnchainCoinSelectionAlgorithm::BranchAndBound,
            OnchainCoinSelectionAlgorithm::LargestFirst,
            OnchainCoinSelectionAlgorithm::OldestFirst,
            OnchainCoinSelectionAlgorithm::SingleRandomDraw,
        ] {
            let selected = wallet
                .clone()
                .select_utxos_with_algorithm(35_000, rate(sat_per_vb), algorithm, None)
                .await
                .unwrap_or_else(|error| panic!("{algorithm:?} at {sat_per_vb}: {error:?}"));
            let total: u64 = selected.iter().map(|coin| coin.value_sats).sum();
            assert!(total > 35_000, "{algorithm:?}");
            // What was selected pays the send it was selected for.
            let fee = wallet
                .clone()
                .calculate_total_fee(
                    recipient(),
                    35_000,
                    rate(sat_per_vb),
                    Some(selected.iter().map(outpoint).collect()),
                )
                .await
                .unwrap_or_else(|error| panic!("{algorithm:?} at {sat_per_vb}: {error:?}"));
            assert!(total >= 35_000 + fee);
        }
        assert_eq!(wallet.held_for_test(), (0, 0));

        let result = wallet
            .clone()
            .send_to_address(recipient(), 35_000, rate(sat_per_vb), None)
            .await
            .unwrap_or_else(|error| panic!("send at {sat_per_vb} sat/vB: {error:?}"));
        accepted(&result);
        let tx = chain.last_broadcast();
        let paid = rate_paid(&chain, &tx);
        assert!(paid >= sat_per_vb * 250, "{paid} at {sat_per_vb}");
    }
}

#[tokio::test]
async fn selection_is_limited_to_the_outputs_it_is_given() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[50_000, 40_000, 30_000, 20_000]).await;
    let coins = spendable(&wallet).await;
    let small: Vec<OnchainOutPoint> = coins
        .iter()
        .filter(|coin| coin.value_sats <= 30_000)
        .map(outpoint)
        .collect();

    let select = |target: u64, among: Option<Vec<OnchainOutPoint>>| {
        wallet.clone().select_utxos_with_algorithm(
            target,
            rate(2),
            OnchainCoinSelectionAlgorithm::LargestFirst,
            among,
        )
    };
    let selected = select(45_000, Some(small.clone())).await.unwrap();
    assert_eq!(selected.len(), 2);
    assert!(selected.iter().all(|coin| coin.value_sats <= 30_000));
    assert_eq!(
        select(60_000, Some(small)).await,
        Err(OnchainWalletError::InsufficientFunds)
    );
    assert_eq!(select(45_000, None).await.unwrap().len(), 1);
    assert_eq!(select(0, None).await, Err(OnchainWalletError::ZeroAmount));
    assert_eq!(
        select(1_000_000, None).await,
        Err(OnchainWalletError::InsufficientFunds)
    );
    let unknown = OnchainOutPoint {
        txid: Txid::from_byte_array([3; 32]).to_string(),
        vout: 0,
    };
    assert_eq!(
        select(10_000, Some(vec![unknown])).await,
        Err(OnchainWalletError::UtxoNotSpendable)
    );
    assert_eq!(wallet.held_for_test(), (0, 0));
}

// ── Concurrency and prepared sends ──────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn sends_at_once_never_spend_a_coin_twice() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let coins = [30_000u64; 6];
    let wallet = funded(dir.path(), &chain, &coins).await;

    let mut sends = Vec::new();
    // To ten addresses: a second payment to one address waits for the first one's answer.
    for n in 0..10 {
        sends.push(tokio::spawn(wallet.clone().send_to_address(
            address_of(40 + n),
            25_000,
            rate(2),
            None,
        )));
    }
    let mut sent = 0;
    for send in sends {
        match send.await.unwrap() {
            Ok(result) => {
                accepted(&result);
                sent += 1;
            }
            Err(error) => assert_eq!(error, OnchainWalletError::InsufficientFunds),
        }
    }
    // Six coins of 30,000 pay six sends of 25,000; the change of all pays one more.
    assert!((6..=7).contains(&sent), "{sent}");

    let broadcasts = chain.broadcasts.lock().unwrap().clone();
    assert_eq!(broadcasts.len(), sent);
    let mut spent = HashSet::new();
    let mut fees = 0;
    for tx in &broadcasts {
        fees += fee_of(&chain, tx);
        for input in &tx.input {
            assert!(
                spent.insert(input.previous_output),
                "a coin was spent twice"
            );
        }
    }
    assert_eq!(
        balance(&wallet).await.total_sats,
        180_000 - 25_000 * sent as u64 - fees
    );
    assert_eq!(wallet.held_for_test(), (0, 0));
}

#[tokio::test]
async fn a_prepared_send_holds_its_coins_until_it_is_broadcast_or_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[50_000, 50_000]).await;
    let prepare = || {
        wallet
            .clone()
            .prepare_send_to_address(recipient(), 30_000, rate(2), None)
    };

    let first = prepare().await.unwrap();
    let second = prepare().await.unwrap();
    assert_eq!(first.inputs().len(), 1);
    assert_ne!(first.inputs(), second.inputs());
    assert_ne!(first.txid(), second.txid());
    assert_eq!(first.recipient_amount_sats(), 30_000);
    assert!(first.mining_fee_sats() > 0);
    assert_eq!(wallet.held_for_test(), (2, 2));
    // Nothing is known to the store, the server or the balance yet.
    assert_eq!(chain.broadcast_count(), 0);
    assert_eq!(stored_rows(&wallet), "");
    assert_eq!(balance(&wallet).await.total_sats, 100_000);
    assert!(spendable(&wallet).await.is_empty());

    // Both coins are held.
    assert_eq!(
        prepare().await.err(),
        Some(OnchainWalletError::InsufficientFunds)
    );
    assert_eq!(
        wallet
            .clone()
            .send_to_address(recipient(), 30_000, rate(2), Some(first.inputs()))
            .await,
        Err(OnchainWalletError::UtxoNotSpendable)
    );
    assert_eq!(
        wallet
            .clone()
            .send_all_to_address(recipient(), rate(2), None)
            .await,
        Err(OnchainWalletError::NoSpendableOutputs)
    );

    // Cancelled, the first one's coin and change address go to the next send.
    first.clone().cancel().await.unwrap();
    first.clone().cancel().await.unwrap();
    assert_eq!(
        first.clone().broadcast().await,
        Err(OnchainWalletError::PreparedSendCancelled)
    );
    assert_eq!(wallet.held_for_test(), (1, 1));
    let third = prepare().await.unwrap();
    assert_eq!(third.inputs(), first.inputs());

    let result = second.clone().broadcast().await.unwrap();
    assert_eq!(accepted(&result).to_string(), second.txid());
    assert_eq!(
        chain.last_broadcast().compute_txid().to_string(),
        second.txid()
    );
    assert_eq!(
        fee_of(&chain, &chain.last_broadcast()),
        second.mining_fee_sats()
    );
    assert_eq!(
        second.clone().broadcast().await,
        Err(OnchainWalletError::PreparedSendAlreadyBroadcast)
    );
    assert_eq!(
        second.clone().cancel().await,
        Err(OnchainWalletError::PreparedSendAlreadyBroadcast)
    );
    assert_eq!(wallet.held_for_test(), (1, 1));

    // Dropping one frees its coin too.
    drop(third);
    assert_eq!(wallet.held_for_test(), (0, 0));
    assert_eq!(chain.broadcast_count(), 1);
    // Dropping a broadcast one takes nothing back.
    drop(second);
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    assert_eq!(listed(&wallet).await.len(), 3);
}

#[tokio::test]
async fn a_prepared_send_expires_and_frees_its_coins() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[50_000]).await;
    let prepared = wallet
        .clone()
        .prepare_send_all_to_address(recipient(), rate(2), None)
        .await
        .unwrap();
    assert_eq!(
        prepared.recipient_amount_sats(),
        50_000 - prepared.mining_fee_sats()
    );
    assert_eq!(wallet.held_for_test(), (1, 1));

    wallet.set_prepared_ttl_for_test(0);
    // Any later send finds the coin free.
    let result = wallet
        .clone()
        .send_to_address(recipient(), 20_000, rate(2), None)
        .await
        .unwrap();
    accepted(&result);
    assert_eq!(wallet.held_for_test(), (0, 0));
    assert_eq!(
        prepared.clone().broadcast().await,
        Err(OnchainWalletError::PreparedSendExpired)
    );
    assert_eq!(chain.broadcast_count(), 1);
}

#[tokio::test]
async fn a_prepared_send_survives_a_failed_connection_and_not_a_spent_coin() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[50_000, 20_000]).await;
    let coins = spendable(&wallet).await;
    let big = coins.iter().find(|coin| coin.value_sats == 50_000).unwrap();
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), 30_000, rate(2), Some(vec![outpoint(big)]))
        .await
        .unwrap();

    let unreachable = OnchainWalletError::Connection {
        reason: "unreachable".into(),
    };
    *chain.connect_failure.lock().unwrap() = Some(unreachable.clone());
    chain
        .ping_failures
        .lock()
        .unwrap()
        .push_back(Some(unreachable.clone()));
    assert_eq!(prepared.clone().broadcast().await, Err(unreachable));
    assert_eq!(wallet.held_for_test(), (1, 1));
    *chain.connect_failure.lock().unwrap() = None;

    // Another device with the same seed spends the coin, and it confirms.
    let stolen = chain.spend(
        OutPoint::new(big.txid.parse().unwrap(), big.vout),
        &[(&recipient(), 49_000)],
    );
    chain.confirm(stolen);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        prepared.clone().broadcast().await,
        Err(OnchainWalletError::InputsAlreadySpent)
    );
    assert_eq!(chain.broadcast_count(), 0);
    assert_eq!(wallet.held_for_test(), (0, 0));
    assert_eq!(stored_rows(&wallet), "");
    assert_eq!(
        prepared.clone().broadcast().await,
        Err(OnchainWalletError::PreparedSendCancelled)
    );
    assert_eq!(balance(&wallet).await.spendable_sats, 20_000);
}

pub(super) fn change_script_at(wallet: &Arc<OnchainWallet>, index: u32) -> ScriptBuf {
    let (script, next) = wallet.next_change_for_test();
    if next == index {
        return script;
    }
    panic!("the next change index is {next}, not {index}");
}

pub(super) fn change_of(tx: &Transaction) -> ScriptBuf {
    tx.output
        .iter()
        .find(|output| output.script_pubkey != recipient_script())
        .unwrap()
        .script_pubkey
        .clone()
}

#[tokio::test]
async fn a_send_that_did_not_reach_the_network_takes_no_change_address() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[1_000_000, 100_000]).await;
    let first_script = change_script_at(&wallet, 0);

    // Fee quotes, a cancelled send, a failed connection and 25 refusals by the server: none
    // of them takes a change address, so the next send still uses the first one. Were each
    // to take the next index, the change of the send after them would sit past the 20
    // unused addresses a restore from the seed looks through.
    for _ in 0..3 {
        wallet
            .clone()
            .calculate_total_fee(recipient(), 40_000, rate(2), None)
            .await
            .unwrap();
    }
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .unwrap();
    prepared.cancel().await.unwrap();
    chain
        .ping_failures
        .lock()
        .unwrap()
        .push_back(Some(OnchainWalletError::Timeout));
    assert!(wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .is_err());
    for _ in 0..25 {
        chain.plan_broadcasts(&[FakeBroadcast::Reject(Rejection::FeeTooLow)]);
        let result = wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap();
        assert!(matches!(result, OnchainSendResult::Rejected { .. }));
        assert_eq!(change_of(&chain.last_broadcast()), first_script);
    }

    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );
    assert_eq!(change_of(&chain.last_broadcast()), first_script);

    // A fee bump keeps the change address of the transaction it replaces.
    let mut current = sent;
    for sat_per_vb in [5, 10, 20] {
        current = accepted(
            &wallet
                .clone()
                .bump_fee_by_rbf(current.to_string(), rate(sat_per_vb))
                .await
                .unwrap(),
        );
        assert_eq!(change_of(&chain.last_broadcast()), first_script);
    }

    // An address a transaction in the network pays to is not given to another one,
    // whether that transaction is pending, of unknown outcome or only held.
    let second_script = change_script_at(&wallet, 1);
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    wallet
        .clone()
        .send_to_address(recipient(), 10_000, rate(2), None)
        .await
        .unwrap();
    assert_eq!(change_of(&chain.last_broadcast()), second_script);
    // It arrived after all.
    chain.add_tx(chain.last_broadcast());
    // A sync finds it, and the next payment to the address is one more payment.
    wallet.clone().sync().await.unwrap();
    let third_script = change_script_at(&wallet, 2);
    let held = wallet
        .clone()
        .prepare_send_to_address(recipient(), 10_000, rate(2), None)
        .await
        .unwrap();
    let fourth_script = change_script_at(&wallet, 3);
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 10_000, rate(2), None)
            .await
            .unwrap(),
    );
    assert_eq!(change_of(&chain.last_broadcast()), fourth_script);
    // The held one let go, its address is the lowest free one again.
    held.cancel().await.unwrap();
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 10_000, rate(2), None)
            .await
            .unwrap(),
    );
    assert_eq!(change_of(&chain.last_broadcast()), third_script);

    // The same seed in an empty store finds every coin.
    for tx in chain.broadcasts.lock().unwrap().iter() {
        if chain.has_tx(tx.compute_txid()) {
            chain.confirm(tx.compute_txid());
        }
    }
    wallet.clone().sync().await.unwrap();
    let here = balance(&wallet).await.total_sats;
    let restore_dir = tempfile::tempdir().unwrap();
    let restored = open(restore_dir.path(), &chain);
    restored.clone().full_scan(None).await.unwrap();
    assert_eq!(balance(&restored).await.total_sats, here);
}

// ── Fee bumps ───────────────────────────────────────────────────────────

#[tokio::test]
async fn a_fee_bump_replaces_the_transaction_and_keeps_its_payment() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );
    let original_tx = chain.last_broadcast();
    let original_fee = fee_of(&chain, &original_tx);
    wallet.clone().sync().await.unwrap();

    let result = wallet
        .clone()
        .bump_fee_by_rbf(original.to_string(), rate(10))
        .await
        .unwrap();
    let replacement = accepted(&result);
    assert_ne!(replacement, original);
    let tx = chain.last_broadcast();
    assert_eq!(inputs(&tx), inputs(&original_tx));
    assert!(tx.output.iter().any(
        |output| output.script_pubkey == recipient_script() && output.value.to_sat() == 40_000
    ));
    let fee = fee_of(&chain, &tx);
    assert!(fee >= original_fee + tx.weight().to_wu().div_ceil(4));
    let paid = rate_paid(&chain, &tx);
    assert!((2_500..=2_600).contains(&paid), "{paid}");

    // The wallet counts the replacement at once, and the server dropped the original.
    assert!(!chain.has_tx(original));
    assert_eq!(balance(&wallet).await.total_sats, 60_000 - fee);
    let known = listed(&wallet).await;
    assert!(known.contains(&replacement.to_string()));
    assert!(!known.contains(&original.to_string()));
    let rows = pending(&wallet).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].kind, OnchainBroadcastKind::FeeBump);
    assert_eq!(rows[0].replaces_txid, Some(original.to_string()));
    assert_eq!(stored_rows(&wallet), "accepted:rbf:1");

    wallet.clone().sync().await.unwrap();
    assert_eq!(balance(&wallet).await.total_sats, 60_000 - fee);
    assert!(!listed(&wallet).await.contains(&original.to_string()));

    // The replacement can be bumped again.
    let again = wallet
        .clone()
        .bump_fee_by_rbf(replacement.to_string(), rate(20))
        .await
        .unwrap();
    accepted(&again);
    chain.confirm(txid(&again));
    wallet.clone().sync().await.unwrap();
    assert_row_ends(&wallet, &chain).await;
    assert_eq!(
        balance(&wallet).await.confirmed_sats,
        60_000 - fee_of(&chain, &chain.last_broadcast())
    );
}

#[tokio::test]
async fn a_fee_bump_adds_a_confirmed_coin_when_the_change_is_too_small() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[41_000, 30_000]).await;
    let coins = spendable(&wallet).await;
    let small = coins.iter().find(|coin| coin.value_sats == 41_000).unwrap();
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), Some(vec![outpoint(small)]))
            .await
            .unwrap(),
    );
    let original_tx = chain.last_broadcast();

    let result = wallet
        .clone()
        .bump_fee_by_rbf(original.to_string(), rate(20))
        .await
        .unwrap();
    accepted(&result);
    let tx = chain.last_broadcast();
    assert_eq!(tx.input.len(), 2);
    assert!(inputs(&tx).is_superset(&inputs(&original_tx)));
    assert!(tx.output.iter().any(
        |output| output.script_pubkey == recipient_script() && output.value.to_sat() == 40_000
    ));
    assert_eq!(
        balance(&wallet).await.total_sats,
        71_000 - 40_000 - fee_of(&chain, &tx)
    );
}

#[tokio::test]
async fn a_fee_bump_is_refused_for_transactions_it_cannot_or_must_not_replace() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 50_000]).await;
    let coins = spendable(&wallet).await;
    let funding = coins[0].txid.clone();
    let bump =
        |txid: String, fee_rate: OnchainFeeRate| wallet.clone().bump_fee_by_rbf(txid, fee_rate);

    assert!(matches!(
        bump("nonsense".into(), rate(10)).await,
        Err(OnchainWalletError::InvalidInput { .. })
    ));
    assert_eq!(
        bump(Txid::from_byte_array([5; 32]).to_string(), rate(10)).await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    assert_eq!(
        bump(funding, rate(10)).await,
        Err(OnchainWalletError::TransactionAlreadyConfirmed)
    );

    // A pending payment to the wallet is someone else's to bump.
    let address = wallet.clone().new_address().await.unwrap();
    let incoming = chain.receive(&address, 5_000);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        bump(incoming.to_string(), rate(10)).await,
        Err(OnchainWalletError::TransactionNotOwned)
    );

    // A spend of the wallet's coin that does not signal replace-by-fee, as another wallet
    // on the same seed could make.
    let big = coins
        .iter()
        .find(|coin| coin.value_sats == 100_000)
        .unwrap();
    let final_spend = chain.spend(
        OutPoint::new(big.txid.parse().unwrap(), big.vout),
        &[(&recipient(), 99_000)],
    );
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        bump(final_spend.to_string(), rate(10)).await,
        Err(OnchainWalletError::TransactionNotReplaceable)
    );

    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 20_000, rate(4), None)
            .await
            .unwrap(),
    );
    let sent_tx = chain.last_broadcast();
    let paid = rate_paid(&chain, &sent_tx);
    let min = named_rate(bump(sent.to_string(), rate(1)).await);
    assert_one_sat_per_vbyte_above(min, paid);
    for fee_rate in [
        rate(4),
        OnchainFeeRate {
            sat_per_kwu: min - 1,
        },
    ] {
        assert_eq!(
            bump(sent.to_string(), fee_rate).await,
            Err(OnchainWalletError::ReplacementFeeTooLow {
                min_sat_per_kwu: min
            })
        );
    }
    assert_eq!(
        bump(
            sent.to_string(),
            OnchainFeeRate {
                sat_per_kwu: 2_000_000
            }
        )
        .await,
        Err(OnchainWalletError::FeeRateTooHigh {
            max_sat_per_kwu: 1_250_000
        })
    );

    // A second payment spends the change of the first: replacing the first would cancel it.
    // The error names the transaction whose fee can be raised instead.
    let second = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 10_000, rate(4), None)
            .await
            .unwrap(),
    );
    assert_eq!(
        bump(sent.to_string(), rate(30)).await,
        Err(OnchainWalletError::TransactionHasDescendant {
            descendant_txid: second.to_string()
        })
    );
    // With a third on top of the second, it is the third.
    let third = accepted(
        &wallet
            .clone()
            .send_all_to_address(recipient(), rate(4), None)
            .await
            .unwrap(),
    );
    for stuck in [sent, second] {
        assert_eq!(
            bump(stuck.to_string(), rate(30)).await,
            Err(OnchainWalletError::TransactionHasDescendant {
                descendant_txid: third.to_string()
            })
        );
    }

    assert_eq!(chain.broadcast_count(), 3);
    assert_eq!(wallet.held_for_test(), (0, 0));
}

#[tokio::test]
async fn a_send_of_everything_has_no_change_to_bump_from() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let sent = accepted(
        &wallet
            .clone()
            .send_all_to_address(recipient(), rate(2), None)
            .await
            .unwrap(),
    );
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), rate(10))
            .await,
        Err(OnchainWalletError::NoChangeOutput)
    );
    assert_eq!(wallet.held_for_test(), (0, 0));

    // With another confirmed coin the bump pays from that.
    fund(&wallet, &chain, 30_000).await;
    wallet.clone().sync().await.unwrap();
    let result = wallet
        .clone()
        .bump_fee_by_rbf(sent.to_string(), rate(10))
        .await
        .unwrap();
    accepted(&result);
    let tx = chain.last_broadcast();
    assert_eq!(tx.input.len(), 2);
    assert!(tx
        .output
        .iter()
        .any(|output| output.script_pubkey == recipient_script()));
}

#[tokio::test]
async fn a_refused_or_lost_fee_bump_leaves_the_original_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );
    let after_send = balance(&wallet).await;

    chain.plan_broadcasts(&[FakeBroadcast::Reject(Rejection::FeeTooLow)]);
    let refused = wallet
        .clone()
        .bump_fee_by_rbf(original.to_string(), rate(10))
        .await
        .unwrap();
    assert!(matches!(refused, OnchainSendResult::Rejected { .. }));
    assert_eq!(balance(&wallet).await, after_send);
    assert!(listed(&wallet).await.contains(&original.to_string()));
    assert!(!listed(&wallet).await.contains(&txid(&refused).to_string()));
    assert_eq!(stored_rows(&wallet), "accepted:send:1");

    // A bump whose answer is lost counts until a sync finds the server never got it.
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let lost = wallet
        .clone()
        .bump_fee_by_rbf(original.to_string(), rate(12))
        .await
        .unwrap();
    assert!(matches!(lost, OnchainSendResult::Unknown { .. }));
    assert!(listed(&wallet).await.contains(&txid(&lost).to_string()));
    assert!(!listed(&wallet).await.contains(&original.to_string()));
    assert_eq!(stored_rows(&wallet), "accepted:send:1,unknown:rbf:1");
    // While it is open the original is not among the wallet's transactions, so it cannot
    // be bumped a second time. The replacement can be sent again.
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(14))
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );

    wallet.clone().sync().await.unwrap();
    assert_eq!(balance(&wallet).await, after_send);
    assert!(listed(&wallet).await.contains(&original.to_string()));
    assert!(!listed(&wallet).await.contains(&txid(&lost).to_string()));
    // The lost one left the list, and the bump can be made anew.
    assert_eq!(stored_rows(&wallet), "accepted:send:1");

    // And then it can.
    let result = wallet
        .clone()
        .bump_fee_by_rbf(original.to_string(), rate(14))
        .await
        .unwrap();
    let bump = accepted(&result);
    // It took the place of the original and of the dropped bump.
    assert_eq!(stored_rows(&wallet), "accepted:rbf:1");
    assert_eq!(retired_rows(&wallet), 2);
    // The dropped one spends the same coin, so it is gone for good once the bump is deep.
    assert_eq!(
        wallet
            .clone()
            .rebroadcast_transaction(txid(&lost).to_string())
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    chain.confirm(bump);
    wallet.clone().sync().await.unwrap();
    assert_row_ends(&wallet, &chain).await;
}

#[tokio::test]
async fn a_payment_sent_before_the_primary_type_changed_can_be_bumped() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );
    let original_tx = chain.last_broadcast();
    wallet
        .clone()
        .set_primary_address_type(Taproot)
        .await
        .unwrap();

    let result = wallet
        .clone()
        .bump_fee_by_rbf(original.to_string(), rate(10))
        .await
        .unwrap();
    accepted(&result);
    let tx = chain.last_broadcast();
    assert_eq!(inputs(&tx), inputs(&original_tx));
    assert_eq!(tx.output.len(), 2);
    assert_eq!(
        balance(&wallet).await.total_sats,
        60_000 - fee_of(&chain, &tx)
    );
}

// ── Child pays for parent ───────────────────────────────────────────────

#[tokio::test]
async fn a_child_spends_the_wallets_outputs_of_a_pending_parent() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let parent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), None)
            .await
            .unwrap(),
    );
    let parent_tx = chain.last_broadcast();
    let parent_fee = fee_of(&chain, &parent_tx);
    let change_vout = parent_tx
        .output
        .iter()
        .position(|output| output.script_pubkey != recipient_script())
        .unwrap() as u32;

    // The child's rate is worked out from the server's estimate, asked for now.
    assert_eq!(chain.fee_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        wallet
            .clone()
            .calculate_cpfp_fee_rate(parent.to_string(), true, None)
            .await,
        Err(OnchainWalletError::FeeEstimateUnavailable)
    );
    chain
        .fee_estimates
        .lock()
        .unwrap()
        .extend([(2, 0.0002), (6, 0.00008)]);
    let urgent = wallet
        .clone()
        .calculate_cpfp_fee_rate(parent.to_string(), true, None)
        .await
        .unwrap();
    let relaxed = wallet
        .clone()
        .calculate_cpfp_fee_rate(parent.to_string(), false, None)
        .await
        .unwrap();
    assert!(urgent.sat_per_kwu > 5_000, "{urgent:?}");
    assert!(
        relaxed.sat_per_kwu > 2_000 && relaxed < urgent,
        "{relaxed:?}"
    );
    assert_eq!(
        wallet
            .clone()
            .calculate_cpfp_fee_rate_for_target(parent.to_string(), rate(20), None)
            .await,
        Ok(urgent)
    );

    let result = wallet
        .clone()
        .accelerate_by_cpfp(parent.to_string(), None, None)
        .await
        .unwrap();
    let child = accepted(&result);
    let tx = chain.last_broadcast();
    assert_eq!(
        inputs(&tx),
        HashSet::from([OutPoint::new(parent, change_vout)])
    );
    assert_eq!(tx.output.len(), 1);
    let fee = fee_of(&chain, &tx);
    // Parent and child together pay the 2-block estimate of 20 sat/vB.
    let package = (parent_fee + fee) * 1000 / (parent_tx.weight().to_wu() + tx.weight().to_wu());
    assert!((5_000..=5_200).contains(&package), "{package}");

    // The child pays into the wallet's own change.
    let balance = balance(&wallet).await;
    assert_eq!(balance.total_sats, 60_000 - parent_fee - fee);
    assert_eq!(balance.spendable_sats, balance.total_sats);
    assert_eq!(stored_rows(&wallet), "accepted:send:1,accepted:cpfp:1");
    assert!(listed(&wallet).await.contains(&child.to_string()));

    // Nothing is left of the parent to spend.
    assert_eq!(
        wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(rate(30)), None)
            .await,
        Err(OnchainWalletError::NoSpendableOutputs)
    );
    assert_eq!(
        wallet
            .clone()
            .calculate_cpfp_fee_rate(parent.to_string(), true, None)
            .await,
        Err(OnchainWalletError::NoSpendableOutputs)
    );
}

#[tokio::test]
async fn a_child_can_speed_up_an_incoming_payment_and_pay_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    let parent = chain.receive(&address, 50_000);
    wallet.clone().sync().await.unwrap();
    // The wallet does not spend this coin on its own, but speeds it up when asked.
    assert_eq!(balance(&wallet).await.spendable_sats, 0);

    let cpfp = |txid: String, fee_rate: Option<OnchainFeeRate>, destination: Option<String>| {
        wallet
            .clone()
            .accelerate_by_cpfp(txid, fee_rate, destination)
    };
    assert!(matches!(
        cpfp("zz".into(), Some(rate(10)), None).await,
        Err(OnchainWalletError::InvalidInput { .. })
    ));
    assert_eq!(
        cpfp(
            Txid::from_byte_array([4; 32]).to_string(),
            Some(rate(10)),
            None
        )
        .await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    assert_eq!(
        cpfp(parent.to_string(), Some(rate(10)), Some("nope".into())).await,
        Err(OnchainWalletError::InvalidAddress)
    );
    assert_eq!(
        cpfp(
            parent.to_string(),
            Some(OnchainFeeRate { sat_per_kwu: 1 }),
            None
        )
        .await,
        Err(OnchainWalletError::FeeRateTooLow {
            min_sat_per_kwu: 250
        })
    );
    // A rate at which the output costs more to spend than it holds.
    assert_eq!(
        cpfp(parent.to_string(), Some(rate(2_000)), None).await,
        Err(OnchainWalletError::UneconomicalOutputs)
    );
    assert_eq!(wallet.held_for_test(), (0, 0));
    assert_eq!(chain.broadcast_count(), 0);

    let result = cpfp(parent.to_string(), Some(rate(10)), Some(recipient()))
        .await
        .unwrap();
    accepted(&result);
    let tx = chain.last_broadcast();
    assert_eq!(inputs(&tx), HashSet::from([OutPoint::new(parent, 0)]));
    assert_eq!(tx.output.len(), 1);
    assert_eq!(tx.output[0].script_pubkey, recipient_script());
    let paid = rate_paid(&chain, &tx);
    assert!((2_500..=2_600).contains(&paid), "{paid}");
    assert_eq!(balance(&wallet).await.total_sats, 0);

    chain.confirm(parent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        cpfp(parent.to_string(), Some(rate(10)), None).await,
        Err(OnchainWalletError::TransactionAlreadyConfirmed)
    );
}

#[tokio::test]
async fn two_children_built_at_once_do_not_share_an_output_or_an_address() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let first = wallet.clone().new_address().await.unwrap();
    let second = wallet.clone().new_address().await.unwrap();
    let parent_a = chain.receive(&first, 50_000);
    let parent_b = chain.receive(&second, 50_000);
    wallet.clone().sync().await.unwrap();

    chain.plan_broadcasts(&[FakeBroadcast::Lose, FakeBroadcast::Lose]);
    let (a, b) = tokio::join!(
        wallet
            .clone()
            .accelerate_by_cpfp(parent_a.to_string(), Some(rate(5)), None),
        wallet
            .clone()
            .accelerate_by_cpfp(parent_b.to_string(), Some(rate(5)), None),
    );
    a.unwrap();
    b.unwrap();
    let broadcasts = chain.broadcasts.lock().unwrap().clone();
    assert_eq!(broadcasts.len(), 2);
    assert_ne!(
        broadcasts[0].output[0].script_pubkey,
        broadcasts[1].output[0].script_pubkey
    );
    assert!(inputs(&broadcasts[0]).is_disjoint(&inputs(&broadcasts[1])));
}

// ── Fee estimates ───────────────────────────────────────────────────────

#[tokio::test]
async fn fee_estimates_are_fetched_only_when_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );
    wallet.clone().sync().await.unwrap();
    // Opening, syncing and sending never ask for an estimate.
    assert_eq!(chain.fee_calls.load(Ordering::SeqCst), 0);

    chain.fee_estimates.lock().unwrap().extend([
        (1, 0.0005),
        (3, 0.00012345),
        (6, 0.000001),
        (144, 2.0),
    ]);
    let estimates = wallet
        .clone()
        .estimate_fee_rates(vec![1, 3, 6, 25, 144])
        .await
        .unwrap();
    let rates: Vec<(u32, Option<u64>)> = estimates
        .iter()
        .map(|estimate| {
            (
                estimate.target_blocks,
                estimate.fee_rate.map(|fee_rate| fee_rate.sat_per_kwu),
            )
        })
        .collect();
    assert_eq!(
        rates,
        vec![
            (1, Some(12_500)),
            (3, Some(3_087)),
            // Below what nodes relay: raised to 1 sat/vB.
            (6, Some(250)),
            // The server has none.
            (25, None),
            // 200,000 sat/vB is no estimate to act on.
            (144, None),
        ]
    );
    assert_eq!(chain.fee_calls.load(Ordering::SeqCst), 1);

    for targets in [vec![], vec![0], vec![1009], vec![1; 33]] {
        assert!(matches!(
            wallet.clone().estimate_fee_rates(targets).await,
            Err(OnchainWalletError::InvalidInput { .. })
        ));
    }
    assert_eq!(chain.fee_calls.load(Ordering::SeqCst), 1);

    *chain.fee_failure.lock().unwrap() = Some(OnchainWalletError::Timeout);
    let connects = chain.connects.load(Ordering::SeqCst);
    assert_eq!(
        wallet.clone().estimate_fee_rates(vec![1]).await,
        Err(OnchainWalletError::Timeout)
    );
    // The connection that timed out is not used again.
    *chain.fee_failure.lock().unwrap() = None;
    wallet.clone().estimate_fee_rates(vec![1]).await.unwrap();
    assert_eq!(chain.connects.load(Ordering::SeqCst), connects + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fee_estimates_and_quotes_do_not_wait_for_a_sync() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    chain.fee_estimates.lock().unwrap().insert(1, 0.0001);

    let (started_tx, started_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    *chain.pause.lock().unwrap() = Some((started_tx, release_rx));
    let sync = tokio::spawn(wallet.clone().sync());
    wait_for(started_rx).await;

    let work = async {
        wallet.clone().estimate_fee_rates(vec![1]).await.unwrap();
        wallet
            .clone()
            .calculate_total_fee(recipient(), 40_000, rate(2), None)
            .await
            .unwrap();
        wallet
            .clone()
            .select_utxos_with_algorithm(
                40_000,
                rate(2),
                OnchainCoinSelectionAlgorithm::BranchAndBound,
                None,
            )
            .await
            .unwrap();
        wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap()
    };
    let result = tokio::time::timeout(WAIT, work)
        .await
        .expect("the calls waited for the sync");
    let sent = accepted(&result);

    release_tx.send(()).unwrap();
    sync.await.unwrap().unwrap();
    // The sync asked before the send and is applied after it: the send stays.
    assert!(listed(&wallet).await.contains(&sent.to_string()));
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
}

// ── The check before a broadcast ────────────────────────────────────────

fn foreign_script() -> ScriptBuf {
    ScriptBuf::new_p2wpkh(&bitcoin::WPubkeyHash::from_byte_array([0xcd; 20]))
}

fn refusal(result: Result<(u64, u64), OnchainWalletError>) -> String {
    match result {
        Err(OnchainWalletError::TransactionVerificationFailed { reason }) => reason,
        other => panic!("not refused by the check: {other:?}"),
    }
}

fn inputs_of(tx: &Transaction) -> Vec<OutPoint> {
    tx.input.iter().map(|input| input.previous_output).collect()
}

fn payment_of(amount: u64) -> bitcoin::TxOut {
    bitcoin::TxOut {
        value: bitcoin::Amount::from_sat(amount),
        script_pubkey: recipient_script(),
    }
}

#[tokio::test]
async fn a_payment_that_differs_from_the_request_is_not_broadcast() {
    use super::super::wallet::send_for_test::VerifyForTest;

    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 70_000]).await;
    let coins = spendable(&wallet).await;
    let big = coins
        .iter()
        .find(|coin| coin.value_sats == 100_000)
        .unwrap();
    let other = coins.iter().find(|coin| coin.value_sats == 70_000).unwrap();
    let other = OutPoint::new(other.txid.parse().unwrap(), other.vout);

    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), Some(vec![outpoint(big)]))
        .await
        .unwrap();
    let tx = chain.last_broadcast();
    let fee = fee_of(&chain, &tx);
    let pay = tx
        .output
        .iter()
        .position(|output| output.script_pubkey == recipient_script())
        .unwrap();
    let change = 1 - pay;
    let request = || VerifyForTest {
        payments: vec![payment_of(40_000)],
        inputs: inputs_of(&tx),
        remainder: tx.output[change].script_pubkey.clone(),
        remainder_required: false,
        remainder_ours: true,
        replaced_fee: None,
    };
    let check = |tx: &Transaction| wallet.verify_for_test(tx, rate(2), &request());
    let altered = |alter: &dyn Fn(&mut Transaction)| {
        let mut altered = tx.clone();
        alter(&mut altered);
        refusal(check(&altered))
    };

    // The transaction as built passes.
    assert_eq!(check(&tx), Ok((fee, 40_000)));

    assert_eq!(
        altered(&|tx| tx.version = bitcoin::transaction::Version::ONE),
        "unexpected version"
    );
    assert_eq!(
        altered(&|tx| tx.lock_time = bitcoin::absolute::LockTime::from_consensus(900_000)),
        "lock time is past the chain tip"
    );
    assert_eq!(
        altered(&|tx| tx.lock_time = bitcoin::absolute::LockTime::from_consensus(1_700_000_000)),
        "lock time is past the chain tip"
    );
    assert_eq!(
        altered(&|tx| tx.input.push(tx.input[0].clone())),
        "an input is spent twice"
    );
    assert_eq!(
        altered(&|tx| tx.input[0].previous_output.vout = 7),
        "an input is not a known output"
    );
    assert_eq!(
        altered(&|tx| tx.input[0].witness.clear()),
        "an input is not signed"
    );
    assert_eq!(
        altered(&|tx| tx.input[0].sequence = Sequence::MAX),
        "an input does not signal replace-by-fee"
    );
    assert_eq!(
        altered(&|tx| tx.output[change].value = bitcoin::Amount::from_sat(100)),
        "an output is below the dust limit"
    );
    assert_eq!(
        altered(&|tx| tx.output[change].value = bitcoin::Amount::from_sat(5_000_000)),
        "outputs exceed inputs"
    );
    assert_eq!(
        altered(&|tx| tx.output[pay].value += bitcoin::Amount::from_sat(1)),
        "a payment output is missing or has another amount"
    );
    assert_eq!(
        altered(&|tx| tx.output[pay].script_pubkey = foreign_script()),
        "a payment output is missing or has another amount"
    );
    assert_eq!(
        altered(&|tx| tx.output[change].script_pubkey = foreign_script()),
        "an extra output does not pay where the remainder goes"
    );
    assert_eq!(
        altered(&|tx| {
            let mut extra = tx.output[change].clone();
            extra.value = bitcoin::Amount::from_sat(1_000);
            tx.output[change].value -= bitcoin::Amount::from_sat(1_000);
            tx.output.push(extra);
        }),
        "unexpected outputs"
    );
    assert_eq!(
        altered(&|tx| tx.output[change].value -= bitcoin::Amount::from_sat(5_000)),
        "the fee is above the rate asked for"
    );
    assert_eq!(
        altered(&|tx| tx.output[change].value += bitcoin::Amount::from_sat(100)),
        "the fee is below the rate asked for"
    );
    // One satoshi under the rate asked for is refused: the floor is the whole rate.
    let floor = (tx.weight().to_wu() * 500).div_ceil(1000);
    assert!(fee >= floor);
    let spare_fee = bitcoin::Amount::from_sat(fee - floor + 1);
    assert_eq!(
        altered(&|tx| tx.output[change].value += spare_fee),
        "the fee is below the rate asked for"
    );
    // Built at another rate than the one asked for.
    assert_eq!(
        refusal(wallet.verify_for_test(&tx, rate(9), &request())),
        "the fee is below the rate asked for"
    );
    let other_inputs = VerifyForTest {
        inputs: vec![other],
        ..request()
    };
    assert_eq!(
        refusal(wallet.verify_for_test(&tx, rate(2), &other_inputs)),
        "the inputs are not the ones the transaction was laid out with"
    );
    let another_amount = VerifyForTest {
        payments: vec![payment_of(39_999)],
        ..request()
    };
    assert_eq!(
        refusal(wallet.verify_for_test(&tx, rate(2), &another_amount)),
        "a payment output is missing or has another amount"
    );
    // Change that is said to be the wallet's and is not.
    let mut stolen = tx.clone();
    stolen.output[change].script_pubkey = foreign_script();
    let foreign_change = VerifyForTest {
        remainder: foreign_script(),
        ..request()
    };
    assert_eq!(
        refusal(wallet.verify_for_test(&stolen, rate(2), &foreign_change)),
        "an extra output is not this wallet's"
    );
    // A remainder that must be there and is not.
    let mut dropped = tx.clone();
    dropped.output.remove(change);
    let required = VerifyForTest {
        remainder_required: true,
        ..request()
    };
    assert_eq!(
        refusal(wallet.verify_for_test(&dropped, rate(2), &required)),
        "the output for the remainder is missing"
    );
}

#[tokio::test]
async fn a_drain_or_a_replacement_that_differs_from_the_request_is_not_broadcast() {
    use super::super::wallet::send_for_test::VerifyForTest;

    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 70_000]).await;
    let coins = spendable(&wallet).await;
    let big = coins
        .iter()
        .find(|coin| coin.value_sats == 100_000)
        .unwrap();

    // A payment and its fee bump.
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), Some(vec![outpoint(big)]))
            .await
            .unwrap(),
    );
    let original_tx = chain.last_broadcast();
    let original_fee = fee_of(&chain, &original_tx);
    accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(10))
            .await
            .unwrap(),
    );
    let bump = chain.last_broadcast();
    let bump_fee = fee_of(&chain, &bump);
    let pay = bump
        .output
        .iter()
        .position(|output| output.script_pubkey == recipient_script())
        .unwrap();
    let request = || VerifyForTest {
        payments: vec![payment_of(40_000)],
        inputs: inputs_of(&bump),
        remainder: bump.output[1 - pay].script_pubkey.clone(),
        remainder_required: false,
        remainder_ours: true,
        replaced_fee: Some(original_fee),
    };
    assert_eq!(
        wallet.verify_for_test(&bump, rate(10), &request()),
        Ok((bump_fee, 40_000))
    );
    let altered = |alter: &dyn Fn(&mut Transaction)| {
        let mut altered = bump.clone();
        alter(&mut altered);
        refusal(wallet.verify_for_test(&altered, rate(10), &request()))
    };
    assert_eq!(
        altered(&|tx| tx.output[pay].value -= bitcoin::Amount::from_sat(1_000)),
        "a payment output is missing or has another amount"
    );
    assert_eq!(
        altered(&|tx| tx.output[pay].script_pubkey = foreign_script()),
        "a payment output is missing or has another amount"
    );
    let spare = coins.iter().find(|coin| coin.value_sats == 70_000).unwrap();
    let spare = OutPoint::new(spare.txid.parse().unwrap(), spare.vout);
    assert_eq!(
        altered(&|tx| {
            tx.input[0].previous_output = spare;
            tx.output[1 - pay].value -= bitcoin::Amount::from_sat(30_000);
        }),
        "the inputs are not the ones the transaction was laid out with"
    );
    // A "replacement" that pays no more than the original does.
    let no_raise = VerifyForTest {
        replaced_fee: Some(bump_fee),
        ..request()
    };
    assert_eq!(
        refusal(wallet.verify_for_test(&bump, rate(10), &no_raise)),
        "the fee is below what a replacement must pay"
    );

    // Everything the wallet has, in one output.
    let chain = FakeChain::new();
    let dir = tempfile::tempdir().unwrap();
    let wallet = funded(dir.path(), &chain, &[100_000, 70_000]).await;
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    wallet
        .clone()
        .send_all_to_address(recipient(), rate(2), None)
        .await
        .unwrap();
    let drain = chain.last_broadcast();
    let fee = fee_of(&chain, &drain);
    let all = inputs_of(&drain);
    let request = |destination: ScriptBuf, inputs: Vec<OutPoint>| VerifyForTest {
        payments: Vec::new(),
        inputs,
        remainder: destination,
        remainder_required: true,
        remainder_ours: false,
        replaced_fee: None,
    };
    assert_eq!(
        wallet.verify_for_test(&drain, rate(2), &request(recipient_script(), all.clone())),
        Ok((fee, 170_000 - fee))
    );
    assert_eq!(
        refusal(wallet.verify_for_test(&drain, rate(2), &request(foreign_script(), all.clone()))),
        "an extra output does not pay where the remainder goes"
    );
    assert_eq!(
        refusal(wallet.verify_for_test(
            &drain,
            rate(2),
            &request(recipient_script(), vec![all[0]])
        )),
        "the inputs are not the ones the transaction was laid out with"
    );
    let mut split = drain.clone();
    split.output[0].value -= bitcoin::Amount::from_sat(20_000);
    split.output.push(bitcoin::TxOut {
        value: bitcoin::Amount::from_sat(20_000),
        script_pubkey: foreign_script(),
    });
    assert_eq!(
        refusal(wallet.verify_for_test(&split, rate(2), &request(recipient_script(), all.clone()))),
        "unexpected outputs"
    );
    let mut short = drain.clone();
    short.output[0].value -= bitcoin::Amount::from_sat(20_000);
    assert_eq!(
        refusal(wallet.verify_for_test(&short, rate(2), &request(recipient_script(), all))),
        "the fee is above the rate asked for"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transaction_too_large_to_relay_is_refused() {
    // 1,800 inputs cannot fit whatever their type, and 700 legacy inputs of 592 weight
    // units each are past the 400,000 a node relays.
    for (address_type, coins) in [(NativeSegwit, 1_800), (Legacy, 700)] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = open_with(
            dir.path(),
            &chain,
            MNEMONIC,
            Network::Regtest,
            config(address_type),
        )
        .unwrap();
        let address = wallet.clone().new_address().await.unwrap();
        let funding = chain.receive_outputs(&address, &vec![2_000; coins]);
        chain.confirm(funding);
        wallet.clone().sync().await.unwrap();
        assert_eq!(balance(&wallet).await.spendable_sats, 2_000 * coins as u64);

        assert_eq!(
            wallet
                .clone()
                .send_all_to_address(recipient(), rate(1), None)
                .await,
            Err(OnchainWalletError::TransactionTooLarge)
        );
        // The quote fails as the send does.
        assert_eq!(
            wallet
                .clone()
                .calculate_send_all_fee(recipient(), rate(1), None)
                .await,
            Err(OnchainWalletError::TransactionTooLarge)
        );
        assert_eq!(wallet.held_for_test(), (0, 0));
        assert_eq!(chain.broadcast_count(), 0);

        // A payment that needs fewer coins goes out.
        if address_type == Legacy {
            let result = wallet
                .clone()
                .send_to_address(recipient(), 50_000, rate(1), None)
                .await
                .unwrap();
            accepted(&result);
        }
    }
}

// ── Pure functions ──────────────────────────────────────────────────────

mod properties {
    use proptest::prelude::*;

    use super::super::super::wallet::send_for_test::{
        cpfp_child_rate, rate_from_btc_per_kvb, MAX_FEE_RATE_SAT_PER_KWU, MIN_FEE_RATE_SAT_PER_KWU,
    };
    use super::*;

    proptest! {
        #[test]
        fn a_cpfp_child_brings_the_package_to_the_target(
            parent_fee in 0u64..5_000_000,
            parent_weight in 200u64..400_000,
            child_weight in 200u64..400_000,
            target in 250u64..1_250_000,
        ) {
            let child = cpfp_child_rate(parent_fee, parent_weight, child_weight, target);
            prop_assert!(child >= target);
            let child_fee = (u128::from(child) * u128::from(child_weight)).div_ceil(1000);
            let package_fee = u128::from(parent_fee) + child_fee;
            let package_weight = u128::from(parent_weight) + u128::from(child_weight);
            prop_assert!(package_fee * 1000 >= u128::from(target) * package_weight);
            // And not more than a rounding step above what that takes.
            if u128::from(parent_fee) * 1000 < u128::from(target) * u128::from(parent_weight) {
                let needed = (u128::from(target) * package_weight).div_ceil(1000)
                    - u128::from(parent_fee);
                prop_assert!(child_fee <= needed + u128::from(child_weight) / 1000 + 2);
            }
        }

        #[test]
        fn a_server_estimate_never_becomes_an_absurd_rate(estimate in proptest::num::f64::ANY) {
            if let Some(fee_rate) = rate_from_btc_per_kvb(estimate) {
                prop_assert!(fee_rate.sat_per_kwu >= MIN_FEE_RATE_SAT_PER_KWU);
                prop_assert!(fee_rate.sat_per_kwu <= MAX_FEE_RATE_SAT_PER_KWU);
                prop_assert!(estimate > 0.0);
            }
        }

        #[test]
        fn a_usual_estimate_converts_exactly(sat_per_vb in 1u64..5_000) {
            let estimate = sat_per_vb as f64 / 100_000.0;
            let fee_rate = rate_from_btc_per_kvb(estimate).unwrap();
            let expected = sat_per_vb * 250;
            prop_assert!(fee_rate.sat_per_kwu >= expected && fee_rate.sat_per_kwu <= expected + 1);
        }
    }

    const TYPES: [OnchainAddressType; 4] = [NativeSegwit, Taproot, NestedSegwit, Legacy];
    /// Version, lock time, the two counts and the segwit marker and flag, in weight units.
    const ENVELOPE_WU: u64 = 42;
    /// An output to a native segwit address, the recipient's and the change.
    const OUTPUT_WU: u64 = 124;
    const CHANGE_DUST: u64 = 294;

    /// What an input of each address type weighs at most once signed.
    fn input_wu(address_type: OnchainAddressType) -> u64 {
        match address_type {
            NativeSegwit => 272,
            Taproot => 231,
            NestedSegwit => 364,
            Legacy => 593,
        }
    }

    fn fee_for(sat_per_kwu: u64, weight: u64) -> u64 {
        (sat_per_kwu * weight).div_ceil(1000)
    }

    /// One wallet with random coins of every address type. What `calculate_total_fee`
    /// quotes is what a send built right after pays, the fee is the rate on the planned
    /// weight to the sat, the wallet's balance moves by exactly amount and fee, and a
    /// send is refused exactly when the amount is more than the coins can pay. The most
    /// they can pay is worked out here, from the coins and the weights above.
    fn check_send(
        coins: Vec<(usize, u64)>,
        amount: u64,
        sat_per_kwu: u64,
        choose: Option<Vec<bool>>,
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let chain = FakeChain::new();
            let wallet = open_mixed(dir.path(), &chain);
            for (kind, sats) in &coins {
                fund_type(&wallet, &chain, TYPES[kind % TYPES.len()], *sats).await;
            }
            wallet.clone().sync().await.unwrap();
            let fee_rate = OnchainFeeRate { sat_per_kwu };
            let all = spendable(&wallet).await;
            assert_eq!(all.len(), coins.len());
            let weigh = |coin: &OnchainWalletUtxo| input_wu(coin.account.address_type);
            let chosen: Option<Vec<OnchainOutPoint>> = choose.map(|flags| {
                all.iter()
                    .zip(flags.iter().cycle())
                    .filter(|(_, flag)| **flag)
                    .map(|(coin, _)| outpoint(coin))
                    .collect()
            });
            let chosen = chosen.filter(|chosen| !chosen.is_empty());
            let total: u64 = coins.iter().map(|(_, sats)| sats).sum();
            // Chosen coins are all spent. Left to the wallet, a coin that costs its value
            // to spend stays where it is.
            let spent: Vec<&OnchainWalletUtxo> = match &chosen {
                Some(chosen) => all
                    .iter()
                    .filter(|coin| chosen.contains(&outpoint(coin)))
                    .collect(),
                None => all
                    .iter()
                    .filter(|coin| coin.value_sats > fee_for(sat_per_kwu, weigh(coin)))
                    .collect(),
            };
            let most = if spent.is_empty() {
                0
            } else {
                let weight =
                    ENVELOPE_WU + OUTPUT_WU + spent.iter().map(|coin| weigh(coin)).sum::<u64>();
                spent
                    .iter()
                    .map(|coin| coin.value_sats)
                    .sum::<u64>()
                    .saturating_sub(fee_for(sat_per_kwu, weight))
            };

            let quote = wallet
                .clone()
                .calculate_total_fee(recipient(), amount, fee_rate, chosen.clone())
                .await;
            assert_eq!(wallet.held_for_test(), (0, 0));
            let sent = wallet
                .clone()
                .send_to_address(recipient(), amount, fee_rate, chosen.clone())
                .await;
            assert_eq!(wallet.held_for_test(), (0, 0));

            match sent {
                Ok(result) => {
                    accepted(&result);
                    assert!(
                        amount <= most,
                        "paid {amount}, more than the {most} there is"
                    );
                    let tx = chain.last_broadcast();
                    let fee = fee_of(&chain, &tx);
                    // Nothing is drawn at random, so the quote is the fee.
                    assert_eq!(quote, Ok(fee));
                    let payment = tx
                        .output
                        .iter()
                        .filter(|output| output.script_pubkey == recipient_script())
                        .collect::<Vec<_>>();
                    assert_eq!(payment.len(), 1);
                    assert_eq!(payment[0].value.to_sat(), amount);
                    assert!(tx.output.len() <= 2);
                    let inputs_wu: u64 = tx
                        .input
                        .iter()
                        .map(|input| {
                            let coin = all
                                .iter()
                                .find(|coin| {
                                    coin.txid == input.previous_output.txid.to_string()
                                        && coin.vout == input.previous_output.vout
                                })
                                .expect("an input is one of the wallet's coins");
                            weigh(coin)
                        })
                        .sum();
                    let planned = ENVELOPE_WU + inputs_wu + OUTPUT_WU * tx.output.len() as u64;
                    assert!(tx.weight().to_wu() <= planned);
                    assert!(tx.weight().to_wu() + 8 * tx.input.len() as u64 + 2 >= planned);
                    if tx.output.len() == 2 {
                        assert_eq!(fee, fee_for(sat_per_kwu, planned));
                    } else {
                        // No change: what was left for one is under its dust limit once
                        // its own output is paid for.
                        assert!(fee >= fee_for(sat_per_kwu, planned));
                        assert!(
                            fee < fee_for(sat_per_kwu, planned + OUTPUT_WU) + CHANGE_DUST,
                            "fee {fee} leaves change unmade"
                        );
                    }
                    if let Some(chosen) = &chosen {
                        assert_eq!(tx.input.len(), chosen.len());
                    }
                    assert_eq!(balance(&wallet).await.total_sats, total - amount - fee);
                }
                Err(error) => {
                    assert_eq!(error, OnchainWalletError::InsufficientFunds);
                    assert!(amount > most, "{amount} refused, {most} can be paid");
                    // A quote can still succeed as a "send everything" when the amount
                    // is within the balance; otherwise it fails the same way.
                    if amount > total || chosen.is_some() {
                        assert_eq!(quote, Err(OnchainWalletError::InsufficientFunds));
                    }
                    assert_eq!(chain.broadcast_count(), 0);
                    assert_eq!(balance(&wallet).await.total_sats, total);
                }
            }
        });
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 24, ..ProptestConfig::default() })]

        #[test]
        fn a_send_pays_what_was_quoted_or_fails_for_lack_of_funds(
            coins in proptest::collection::vec((0usize..4, 600u64..120_000), 1..9),
            amount in 294u64..300_000,
            sat_per_kwu in 250u64..40_000,
        ) {
            check_send(coins, amount, sat_per_kwu, None);
        }

        #[test]
        fn a_send_of_chosen_coins_spends_exactly_those(
            coins in proptest::collection::vec((0usize..4, 600u64..120_000), 1..7),
            amount in 294u64..200_000,
            sat_per_kwu in 250u64..20_000,
            choose in proptest::collection::vec(any::<bool>(), 1..7),
        ) {
            check_send(coins, amount, sat_per_kwu, Some(choose));
        }
    }
}

// ── Coins not worth their fee, change and previews ──────────────────────

pub(super) fn open_mixed(dir: &Path, chain: &Arc<FakeChain>) -> Arc<OnchainWallet> {
    let mut config = config(NativeSegwit);
    config.address_types_to_monitor = vec![Taproot, NestedSegwit, Legacy];
    open_with(dir, chain, MNEMONIC, Network::Regtest, config).unwrap()
}

pub(super) async fn fund_type(
    wallet: &Arc<OnchainWallet>,
    chain: &FakeChain,
    address_type: OnchainAddressType,
    sats: u64,
) {
    let address = wallet
        .clone()
        .new_address_for_type(address_type)
        .await
        .unwrap();
    chain.receive_confirmed(&address, sats);
}

pub(super) fn paid_to_recipient(tx: &Transaction) -> u64 {
    tx.output
        .iter()
        .filter(|output| output.script_pubkey == recipient_script())
        .map(|output| output.value.to_sat())
        .sum()
}

#[tokio::test]
async fn a_fee_bump_across_accounts_makes_or_drops_change_as_the_amounts_need() {
    for second in [NativeSegwit, Taproot] {
        // No change in the original: the bump adds a coin and a change output for what
        // the coin leaves.
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = open_mixed(dir.path(), &chain);
        fund_type(&wallet, &chain, NativeSegwit, 30_000).await;
        fund_type(&wallet, &chain, second, 30_001).await;
        wallet.clone().sync().await.unwrap();
        let both: Vec<OnchainOutPoint> = spendable(&wallet).await.iter().map(outpoint).collect();
        fund_type(&wallet, &chain, NativeSegwit, 500_000).await;
        wallet.clone().sync().await.unwrap();
        let sent = accepted(
            &wallet
                .clone()
                .send_to_address(recipient(), 59_700, rate(1), Some(both))
                .await
                .unwrap(),
        );
        let original = chain.last_broadcast();
        assert_eq!(original.output.len(), 1);
        let result = wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), rate(10))
            .await
            .unwrap();
        accepted(&result);
        let bump = chain.last_broadcast();
        assert_eq!(bump.input.len(), 3, "{second:?}");
        assert!(inputs(&original).is_subset(&inputs(&bump)));
        assert_eq!(bump.output.len(), 2);
        assert_eq!(paid_to_recipient(&bump), 59_700);
        let fee = fee_of(&chain, &bump);
        assert!(rate_paid(&chain, &bump) >= 2_500);
        assert_eq!(
            balance(&wallet).await.total_sats,
            560_001 - 59_700 - fee,
            "{second:?}"
        );

        // Change that the higher fee takes below the dust limit goes to the fee.
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = open_mixed(dir.path(), &chain);
        fund_type(&wallet, &chain, NativeSegwit, 30_000).await;
        fund_type(&wallet, &chain, second, 30_001).await;
        wallet.clone().sync().await.unwrap();
        let sent = accepted(
            &wallet
                .clone()
                .send_to_address(recipient(), 58_800, rate(1), None)
                .await
                .unwrap(),
        );
        assert_eq!(chain.last_broadcast().output.len(), 2);
        let result = wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), OnchainFeeRate { sat_per_kwu: 1_200 })
            .await
            .unwrap();
        accepted(&result);
        let bump = chain.last_broadcast();
        assert_eq!(bump.input.len(), 2, "{second:?}");
        assert_eq!(bump.output.len(), 1);
        assert_eq!(paid_to_recipient(&bump), 58_800);
        assert_eq!(fee_of(&chain, &bump), 1_201);
    }
}

#[tokio::test]
async fn a_fee_bump_adds_only_coins_worth_their_fee() {
    // 20 coins of 600 sats cost 1,360 each to spend at 20 sat/vB. Drawn at random they
    // made most bumps fail; the bump takes the coin that pays.
    for _ in 0..5 {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded(dir.path(), &chain, &[50_000]).await;
        let first: Vec<OnchainOutPoint> = spendable(&wallet).await.iter().map(outpoint).collect();
        for _ in 0..20 {
            fund(&wallet, &chain, 600).await;
        }
        let big = fund(&wallet, &chain, 30_000).await;
        wallet.clone().sync().await.unwrap();
        let sent = accepted(
            &wallet
                .clone()
                .send_to_address(recipient(), 49_700, rate(1), Some(first))
                .await
                .unwrap(),
        );
        assert_eq!(chain.last_broadcast().output.len(), 1);
        let result = wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), rate(20))
            .await
            .unwrap();
        accepted(&result);
        let bump = chain.last_broadcast();
        assert_eq!(bump.input.len(), 2);
        assert!(inputs(&bump).contains(&big));
        assert_eq!(paid_to_recipient(&bump), 49_700);
    }

    // With nothing but such coins to add, the bump is refused and holds nothing.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[50_000]).await;
    let first: Vec<OnchainOutPoint> = spendable(&wallet).await.iter().map(outpoint).collect();
    for _ in 0..20 {
        fund(&wallet, &chain, 600).await;
    }
    wallet.clone().sync().await.unwrap();
    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 49_700, rate(1), Some(first))
            .await
            .unwrap(),
    );
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), rate(20))
            .await,
        Err(OnchainWalletError::NoChangeOutput)
    );
    assert_eq!(wallet.held_for_test(), (0, 0));
}

#[tokio::test]
async fn send_all_leaves_coins_that_cost_more_than_they_hold() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    for _ in 0..20 {
        fund(&wallet, &chain, 600).await;
    }
    wallet.clone().sync().await.unwrap();

    // At 50 sat/vB a 600 sat coin costs 3,400 to spend. Spending all 21 delivered 38,525.
    let quote = wallet
        .clone()
        .quote_send_all(recipient(), rate(50), None)
        .await
        .unwrap();
    assert_eq!(quote.left_out_inputs, 20);
    assert_eq!(quote.left_out_sats, 12_000);
    assert_eq!(quote.fee_sats + quote.recipient_amount_sats, 100_000);
    assert!(quote.recipient_amount_sats > 94_000, "{quote:?}");
    assert_eq!(
        wallet
            .clone()
            .calculate_send_all_fee(recipient(), rate(50), None)
            .await,
        Ok(quote.fee_sats)
    );

    // The quote, the prepared send and the transaction agree.
    let prepared = wallet
        .clone()
        .prepare_send_all_to_address(recipient(), rate(50), None)
        .await
        .unwrap();
    assert_eq!(prepared.mining_fee_sats(), quote.fee_sats);
    assert_eq!(
        prepared.recipient_amount_sats(),
        quote.recipient_amount_sats
    );
    assert_eq!(prepared.left_out_inputs(), 20);
    assert_eq!(prepared.left_out_sats(), 12_000);
    assert_eq!(prepared.inputs().len(), 1);
    let result = prepared.clone().broadcast().await.unwrap();
    assert_eq!(
        result,
        OnchainSendResult::Accepted {
            txid: prepared.txid(),
            fee_sats: quote.fee_sats,
        }
    );
    let tx = chain.last_broadcast();
    assert_eq!(tx.input.len(), 1);
    assert_eq!(tx.output.len(), 1);
    assert_eq!(paid_to_recipient(&tx), quote.recipient_amount_sats);
    // What was left out is still the wallet's.
    let left = balance(&wallet).await;
    assert_eq!(left.total_sats, 12_000);
    assert_eq!(left.spendable_sats, 12_000);

    // At 50 sat/vB nothing of the rest is worth sending; at 1 sat/vB all of it is.
    assert_eq!(
        wallet
            .clone()
            .send_all_to_address(recipient(), rate(50), None)
            .await,
        Err(OnchainWalletError::UneconomicalOutputs)
    );
    assert_eq!(
        wallet
            .clone()
            .prepare_send_all_to_address(recipient(), rate(50), None)
            .await
            .err(),
        Some(OnchainWalletError::UneconomicalOutputs)
    );
    assert_eq!(wallet.held_for_test(), (0, 0));
    let quote = wallet
        .clone()
        .quote_send_all(recipient(), rate(1), None)
        .await
        .unwrap();
    assert_eq!(quote.left_out_inputs, 0);
    assert_eq!(quote.fee_sats + quote.recipient_amount_sats, 12_000);
}

#[tokio::test]
async fn send_all_can_be_limited_to_chosen_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 70_000, 50_000, 600]).await;
    let coins = spendable(&wallet).await;
    let chosen: Vec<OnchainOutPoint> = coins
        .iter()
        .filter(|coin| coin.value_sats != 100_000)
        .map(outpoint)
        .collect();

    let quote = wallet
        .clone()
        .quote_send_all(recipient(), rate(10), Some(chosen.clone()))
        .await
        .unwrap();
    // The 600 sat coin among the chosen is not worth its fee at this rate.
    assert_eq!((quote.left_out_inputs, quote.left_out_sats), (1, 600));
    assert_eq!(quote.fee_sats + quote.recipient_amount_sats, 120_000);
    assert_eq!(
        wallet
            .clone()
            .calculate_send_all_fee(recipient(), rate(10), Some(chosen.clone()))
            .await,
        Ok(quote.fee_sats)
    );
    let result = wallet
        .clone()
        .send_all_to_address(recipient(), rate(10), Some(chosen.clone()))
        .await
        .unwrap();
    accepted(&result);
    let tx = chain.last_broadcast();
    assert_eq!(tx.input.len(), 2);
    assert_eq!(tx.output.len(), 1);
    assert_eq!(paid_to_recipient(&tx), quote.recipient_amount_sats);
    assert_eq!(fee_of(&chain, &tx), quote.fee_sats);
    let left: Vec<u64> = spendable(&wallet)
        .await
        .iter()
        .map(|coin| coin.value_sats)
        .collect();
    assert_eq!(left.len(), 2);
    assert!(left.contains(&100_000) && left.contains(&600));

    // A spent output, and no output at all, are refused.
    assert_eq!(
        wallet
            .clone()
            .send_all_to_address(recipient(), rate(10), Some(chosen))
            .await,
        Err(OnchainWalletError::UtxoNotSpendable)
    );
    assert!(matches!(
        wallet
            .clone()
            .send_all_to_address(recipient(), rate(10), Some(Vec::new()))
            .await,
        Err(OnchainWalletError::InvalidInput { .. })
    ));
    assert_eq!(wallet.held_for_test(), (0, 0));
}

#[tokio::test]
async fn a_transaction_with_one_output_of_the_wallet_can_be_replaced() {
    // A child that speeds up an incoming payment, with and without another coin around.
    for spare in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = open(dir.path(), &chain);
        let address = wallet.clone().new_address().await.unwrap();
        let parent = chain.receive(&address, 50_000);
        if spare {
            fund(&wallet, &chain, 80_000).await;
        }
        wallet.clone().sync().await.unwrap();
        let child = accepted(
            &wallet
                .clone()
                .accelerate_by_cpfp(parent.to_string(), Some(rate(10)), None)
                .await
                .unwrap(),
        );
        let child_tx = chain.last_broadcast();
        let result = wallet
            .clone()
            .bump_fee_by_rbf(child.to_string(), rate(40))
            .await
            .unwrap();
        accepted(&result);
        let bump = chain.last_broadcast();
        // The same input and the same address; the higher fee came out of the output.
        assert_eq!(inputs(&bump), inputs(&child_tx), "spare {spare}");
        assert_eq!(bump.output.len(), 1);
        assert_eq!(
            bump.output[0].script_pubkey,
            child_tx.output[0].script_pubkey
        );
        let fee = fee_of(&chain, &bump);
        assert_eq!(bump.output[0].value.to_sat(), 50_000 - fee);
        assert!(rate_paid(&chain, &bump) >= 10_000);
        assert_eq!(
            result,
            OnchainSendResult::Accepted {
                txid: bump.compute_txid().to_string(),
                fee_sats: fee,
            }
        );
        assert!(!listed(&wallet).await.contains(&child.to_string()));
    }

    // Everything the wallet has, sent to one of its own addresses.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let own = wallet.clone().new_address().await.unwrap();
    let sent = accepted(
        &wallet
            .clone()
            .send_all_to_address(own, rate(2), None)
            .await
            .unwrap(),
    );
    let original = chain.last_broadcast();
    accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), rate(10))
            .await
            .unwrap(),
    );
    let bump = chain.last_broadcast();
    assert_eq!(bump.output.len(), 1);
    assert_eq!(
        bump.output[0].script_pubkey,
        original.output[0].script_pubkey
    );
    assert_eq!(
        balance(&wallet).await.total_sats,
        100_000 - fee_of(&chain, &bump)
    );

    // An output that the higher fee would take below the dust limit is not made.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    let parent = chain.receive(&address, 2_000);
    wallet.clone().sync().await.unwrap();
    let child = accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(rate(2)), None)
            .await
            .unwrap(),
    );
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(child.to_string(), rate(20))
            .await,
        Err(OnchainWalletError::InsufficientFunds)
    );
}

#[tokio::test]
async fn a_fee_bump_can_be_previewed_without_touching_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 70_000]).await;
    let coins = spendable(&wallet).await;
    let big = coins
        .iter()
        .find(|coin| coin.value_sats == 100_000)
        .unwrap();
    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), Some(vec![outpoint(big)]))
            .await
            .unwrap(),
    );
    let original = chain.last_broadcast();
    let before = balance(&wallet).await;

    // Two previews of one transaction at once, at different rates.
    let slow = wallet
        .clone()
        .prepare_bump_fee_by_rbf(sent.to_string(), rate(10))
        .await
        .unwrap();
    let fast = wallet
        .clone()
        .prepare_bump_fee_by_rbf(sent.to_string(), rate(20))
        .await
        .unwrap();
    assert!(fast.mining_fee_sats() > slow.mining_fee_sats());
    assert_eq!(slow.recipient_amount_sats(), 40_000);
    for (prepared, sat_per_kwu) in [(&slow, 2_500), (&fast, 5_000)] {
        let paid = prepared.fee_rate().sat_per_kwu;
        assert!(
            paid >= sat_per_kwu && paid < sat_per_kwu + 100,
            "{paid} for {sat_per_kwu}"
        );
        assert_eq!(
            paid,
            prepared.mining_fee_sats() * 1000 / prepared.weight_units()
        );
        assert_eq!(prepared.left_out_inputs(), 0);
        assert_ne!(prepared.txid(), sent.to_string());
    }
    // Nothing was sent, the original is as it was, and no coin is held: the previews
    // spend only what the original spends.
    assert_eq!(chain.broadcast_count(), 1);
    assert_eq!(wallet.held_for_test(), (0, 2));
    assert_eq!(balance(&wallet).await, before);
    assert!(listed(&wallet).await.contains(&sent.to_string()));
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    assert!(spendable(&wallet)
        .await
        .iter()
        .any(|coin| coin.value_sats == 70_000));

    // One is broadcast; the result carries the fee the preview showed.
    let result = fast.clone().broadcast().await.unwrap();
    assert_eq!(
        result,
        OnchainSendResult::Accepted {
            txid: fast.txid(),
            fee_sats: fast.mining_fee_sats(),
        }
    );
    let bump = chain.last_broadcast();
    assert_eq!(bump.weight().to_wu(), fast.weight_units());
    assert_eq!(fee_of(&chain, &bump), fast.mining_fee_sats());
    assert_eq!(inputs(&bump), inputs(&original));
    // The other replaced a transaction that is gone.
    assert_eq!(
        slow.clone().broadcast().await,
        Err(OnchainWalletError::InputsAlreadySpent)
    );
    assert_eq!(chain.broadcast_count(), 2);
    assert_eq!(wallet.held_for_test(), (0, 0));

    // A cancelled preview leaves the transaction to be bumped another way.
    let preview = wallet
        .clone()
        .prepare_bump_fee_by_rbf(fast.txid(), rate(40))
        .await
        .unwrap();
    preview.cancel().await.unwrap();
    accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(fast.txid(), rate(30))
            .await
            .unwrap(),
    );

    // A preview that needs another coin holds that coin and nothing else.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let sent = accepted(
        &wallet
            .clone()
            .send_all_to_address(recipient(), rate(2), None)
            .await
            .unwrap(),
    );
    let spare = fund(&wallet, &chain, 30_000).await;
    wallet.clone().sync().await.unwrap();
    let preview = wallet
        .clone()
        .prepare_bump_fee_by_rbf(sent.to_string(), rate(10))
        .await
        .unwrap();
    assert_eq!(preview.inputs().len(), 2);
    assert_eq!(wallet.held_for_test(), (1, 1));
    assert!(spendable(&wallet).await.is_empty());
    drop(preview);
    assert_eq!(wallet.held_for_test(), (0, 0));
    assert_eq!(spendable(&wallet).await.len(), 1);
    assert_eq!(
        OutPoint::new(
            spendable(&wallet).await[0].txid.parse().unwrap(),
            spendable(&wallet).await[0].vout
        ),
        spare
    );
}

#[tokio::test]
async fn a_child_can_be_previewed() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    chain.fee_estimates.lock().unwrap().insert(2, 0.0002);
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    let parent = chain.receive(&address, 50_000);
    wallet.clone().sync().await.unwrap();

    let preview = wallet
        .clone()
        .prepare_accelerate_by_cpfp(parent.to_string(), Some(rate(10)), None)
        .await
        .unwrap();
    assert_eq!(preview.inputs().len(), 1);
    assert_eq!(
        preview.recipient_amount_sats() + preview.mining_fee_sats(),
        50_000
    );
    assert!(preview.fee_rate().sat_per_kwu >= 2_500);
    assert_eq!(chain.broadcast_count(), 0);
    assert_eq!(wallet.held_for_test(), (1, 1));
    // The parent's output is held: a second child of it has nothing to spend.
    assert_eq!(
        wallet
            .clone()
            .prepare_accelerate_by_cpfp(parent.to_string(), Some(rate(10)), None)
            .await
            .err(),
        Some(OnchainWalletError::NoSpendableOutputs)
    );
    let result = preview.clone().broadcast().await.unwrap();
    assert_eq!(
        result,
        OnchainSendResult::Accepted {
            txid: preview.txid(),
            fee_sats: preview.mining_fee_sats(),
        }
    );
    assert_eq!(stored_rows(&wallet), "accepted:cpfp:1");

    // Without a rate the preview asks the server, as the send does.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    chain.send_prevouts.store(true, Ordering::SeqCst);
    chain.fee_estimates.lock().unwrap().insert(2, 0.0002);
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    let parent = chain.receive(&address, 50_000);
    wallet.clone().sync().await.unwrap();
    let preview = wallet
        .clone()
        .prepare_accelerate_by_cpfp(parent.to_string(), None, None)
        .await
        .unwrap();
    assert!(preview.fee_rate().sat_per_kwu >= 5_000);
}

// ── Whose unconfirmed coins count ───────────────────────────────────────

#[tokio::test]
async fn an_unconfirmed_coin_is_trusted_only_when_the_wallet_made_its_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );
    let first = chain.last_broadcast();
    let change = first
        .output
        .iter()
        .find(|output| output.script_pubkey != recipient_script())
        .unwrap()
        .clone();
    let change_sats = change.value.to_sat();

    // The wallet's own change is trusted, and so is the change of a payment made from it.
    let now = balance(&wallet).await;
    assert_eq!(now.trusted_pending_sats, change_sats);
    assert_eq!(now.untrusted_pending_sats, 0);
    assert_eq!(now.spendable_sats, change_sats);
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 10_000, rate(2), None)
            .await
            .unwrap(),
    );
    let second = chain.last_broadcast();
    let second_change = change_sats - 10_000 - fee_of(&chain, &second);
    let now = balance(&wallet).await;
    assert_eq!(now.trusted_pending_sats, second_change);
    assert_eq!(now.spendable_sats, second_change);
    chain.confirm(sent);
    chain.confirm(second.compute_txid());

    // Someone else pays an unconfirmed coin to that change address. The address being on
    // the change keychain does not make the sender this wallet.
    let change_address = Address::from_script(&change.script_pubkey, Network::Regtest)
        .unwrap()
        .to_string();
    chain.receive(&change_address, 500_000);
    wallet.clone().sync().await.unwrap();
    let now = balance(&wallet).await;
    assert_eq!(now.confirmed_sats, second_change);
    assert_eq!(now.trusted_pending_sats, 0);
    assert_eq!(now.untrusted_pending_sats, 500_000);
    assert_eq!(now.spendable_sats, second_change);
    assert_eq!(now.total_sats, second_change + 500_000);
    // What a send may spend is what the balance calls spendable.
    let coins = spendable(&wallet).await;
    assert_eq!(coins.len(), 1);
    assert_eq!(coins[0].value_sats, second_change);
    assert_eq!(
        wallet
            .clone()
            .send_to_address(recipient(), 100_000, rate(2), None)
            .await,
        Err(OnchainWalletError::InsufficientFunds)
    );
    let account = wallet
        .clone()
        .get_balance_for_address_type(NativeSegwit)
        .await
        .unwrap();
    assert_eq!(account.spendable_sats, second_change);
    assert_eq!(account.total_sats, second_change + 500_000);

    // A wallet opened to count such coins spends it, and says so in the balance.
    let dir = tempfile::tempdir().unwrap();
    let mut counting = config(NativeSegwit);
    counting.include_untrusted_pending_in_spendable = true;
    let wallet = open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, counting).unwrap();
    wallet.clone().full_scan(None).await.unwrap();
    let now = balance(&wallet).await;
    assert_eq!(now.untrusted_pending_sats, 500_000);
    assert_eq!(now.spendable_sats, second_change + 500_000);
    assert_eq!(spendable(&wallet).await.len(), 2);

    // The output of a child that speeds up an incoming payment falls with that payment.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    let parent = chain.receive(&address, 50_000);
    wallet.clone().sync().await.unwrap();
    accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(rate(5)), None)
            .await
            .unwrap(),
    );
    let child_fee = fee_of(&chain, &chain.last_broadcast());
    let now = balance(&wallet).await;
    assert_eq!(now.trusted_pending_sats, 0);
    assert_eq!(now.untrusted_pending_sats, 50_000 - child_fee);
    assert_eq!(now.spendable_sats, 0);
    assert!(spendable(&wallet).await.is_empty());
}

// ── The child's rate ────────────────────────────────────────────────────

#[tokio::test]
async fn the_child_rate_counts_the_destination_and_the_known_ancestors() {
    let target = OnchainFeeRate { sat_per_kwu: 5_000 };
    let package_rate = |fees: &[u64], txs: &[&Transaction]| {
        let fee: u64 = fees.iter().sum();
        let weight: u64 = txs.iter().map(|tx| tx.weight().to_wu()).sum();
        fee * 1000 / weight
    };

    // A pay-to-taproot destination makes a heavier child than a change address does, so
    // the same target needs another rate. Each rate brings its own package to the target.
    let taproot = "bcrt1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqvg32hk".to_string();
    let mut rates = Vec::new();
    for destination in [None, Some(taproot)] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded(dir.path(), &chain, &[100_000]).await;
        let parent = accepted(
            &wallet
                .clone()
                .send_to_address(recipient(), 20_000, rate(1), None)
                .await
                .unwrap(),
        );
        let parent_tx = chain.last_broadcast();
        let child_rate = wallet
            .clone()
            .calculate_cpfp_fee_rate_for_target(parent.to_string(), target, destination.clone())
            .await
            .unwrap();
        accepted(
            &wallet
                .clone()
                .accelerate_by_cpfp(parent.to_string(), Some(child_rate), destination)
                .await
                .unwrap(),
        );
        let child = chain.last_broadcast();
        let fees = [fee_of(&chain, &parent_tx), fee_of(&chain, &child)];
        let paid = package_rate(&fees, &[&parent_tx, &child]);
        assert!((5_000..5_150).contains(&paid), "{paid}");
        rates.push(child_rate.sat_per_kwu);
    }
    assert_ne!(rates[0], rates[1]);

    // A payment at 1 sat/vB, and a second one from its change at 1 sat/vB. A child of the
    // second has to lift both.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 20_000, rate(1), None)
            .await
            .unwrap(),
    );
    let grandparent = chain.last_broadcast();
    let parent_txid = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 10_000, rate(1), None)
            .await
            .unwrap(),
    );
    let parent = chain.last_broadcast();
    let child_rate = wallet
        .clone()
        .calculate_cpfp_fee_rate_for_target(parent_txid.to_string(), target, None)
        .await
        .unwrap();
    accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent_txid.to_string(), Some(child_rate), None)
            .await
            .unwrap(),
    );
    let child = chain.last_broadcast();
    let fees = [
        fee_of(&chain, &grandparent),
        fee_of(&chain, &parent),
        fee_of(&chain, &child),
    ];
    let paid = package_rate(&fees, &[&grandparent, &parent, &child]);
    assert!((5_000..5_150).contains(&paid), "{paid}");
    // Counting the parent alone would leave the three under the target.
    assert!(package_rate(&fees[1..], &[&parent, &child]) > 5_150);
}

#[tokio::test]
async fn a_parent_with_an_unknown_fee_needs_a_rate_from_the_caller() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    // The server does not hand out the transactions the incoming payment spends.
    assert!(!chain.send_prevouts.load(Ordering::SeqCst));
    chain.fee_estimates.lock().unwrap().insert(2, 0.0002);
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    let parent = chain.receive(&address, 50_000);
    wallet.clone().sync().await.unwrap();

    assert_eq!(
        wallet
            .clone()
            .calculate_cpfp_fee_rate_for_target(parent.to_string(), rate(20), None)
            .await,
        Err(OnchainWalletError::TransactionFeeUnknown)
    );
    assert_eq!(
        wallet
            .clone()
            .calculate_cpfp_fee_rate(parent.to_string(), true, None)
            .await,
        Err(OnchainWalletError::TransactionFeeUnknown)
    );
    assert_eq!(
        wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), None, None)
            .await,
        Err(OnchainWalletError::TransactionFeeUnknown)
    );
    assert_eq!(chain.broadcast_count(), 0);
    assert_eq!(wallet.held_for_test(), (0, 0));
    // With a rate the child is made.
    accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(rate(20)), None)
            .await
            .unwrap(),
    );
}

// ── Dropped broadcasts ──────────────────────────────────────────────────

/// A wallet with a send the server took and then lost, which a sync marked dropped.
pub(super) async fn with_a_dropped_send(
    dir: &Path,
    chain: &Arc<FakeChain>,
    coins: &[u64],
) -> (Arc<OnchainWallet>, Transaction) {
    let wallet = funded(dir, chain, coins).await;
    wallet.set_eviction_grace_for_test(0);
    let before = balance(&wallet).await;
    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), None)
            .await
            .unwrap(),
    );
    let tx = chain.last_broadcast();
    // The server's mempool purges it, as a full one does with a low fee. Other nodes may
    // keep it.
    chain.drop_tx(sent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    assert!(!listed(&wallet).await.contains(&sent.to_string()));
    assert_eq!(balance(&wallet).await, before);
    assert_eq!(spendable(&wallet).await.len(), coins.len());
    (wallet, tx)
}

#[tokio::test]
async fn a_dropped_send_stays_listed_and_can_be_sent_again() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, tx) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;
    let sent = tx.compute_txid();
    let row = pending(&wallet).await.remove(0);
    assert_eq!(
        (row.txid.clone(), row.state, row.fee_sats),
        (
            sent.to_string(),
            OnchainBroadcastState::Dropped,
            fee_of(&chain, &tx)
        )
    );

    // A restart keeps the entry and the signed transaction.
    wallet.clone().stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    assert_eq!(pending(&wallet).await, vec![row]);
    assert_eq!(balance(&wallet).await.spendable_sats, 200_000);

    let again = wallet
        .clone()
        .rebroadcast_transaction(sent.to_string())
        .await
        .unwrap();
    assert_eq!(resent(&again), sent);
    assert_eq!(chain.last_broadcast(), tx);
    assert!(chain.has_tx(sent));
    // It counts again: its coins are spent and it is among the wallet's transactions.
    assert_eq!(stored_rows(&wallet), "accepted:send:2");
    assert!(listed(&wallet).await.contains(&sent.to_string()));
    assert_eq!(
        balance(&wallet).await.total_sats,
        200_000 - 40_000 - fee_of(&chain, &tx)
    );
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send:2");
    chain.confirm(sent);
    wallet.clone().sync().await.unwrap();
    assert_row_ends(&wallet, &chain).await;
}

#[tokio::test]
async fn a_dropped_send_that_is_sent_again_without_an_answer_counts_until_a_sync_says_otherwise() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, tx) = with_a_dropped_send(dir.path(), &chain, &[100_000]).await;
    let sent = tx.compute_txid();

    // A refusal says nothing about the copy another node may have: it stays as sent.
    chain.plan_broadcasts(&[FakeBroadcast::Reject(Rejection::MissingInputs)]);
    let refused = wallet
        .clone()
        .rebroadcast_transaction(sent.to_string())
        .await
        .unwrap();
    assert!(matches!(refused, OnchainRebroadcastResult::Refused { .. }));
    assert_eq!(stored_rows(&wallet), "unknown:send:2");
    assert!(listed(&wallet).await.contains(&sent.to_string()));
    let spent = 40_000 + fee_of(&chain, &tx);
    assert_eq!(balance(&wallet).await.total_sats, 100_000 - spent);

    // The server still does not have it: dropped again, with the attempt counted.
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:2");
    assert_eq!(balance(&wallet).await.total_sats, 100_000);

    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let lost = wallet
        .clone()
        .rebroadcast_transaction(sent.to_string())
        .await
        .unwrap();
    assert!(matches!(lost, OnchainRebroadcastResult::Unknown { .. }));
    assert_eq!(stored_rows(&wallet), "unknown:send:3");
    assert_eq!(balance(&wallet).await.total_sats, 100_000 - spent);
}

#[tokio::test]
async fn a_dropped_send_can_be_replaced_at_a_higher_fee() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, tx) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;
    let sent = tx.compute_txid();

    // A prepared replacement holds the coins of the dropped transaction, so nothing else
    // spends them, the dropped transaction itself included.
    let prepared = wallet
        .clone()
        .prepare_bump_fee_by_rbf(sent.to_string(), rate(10))
        .await
        .unwrap();
    assert_eq!(wallet.held_for_test(), (tx.input.len(), 1));
    assert_eq!(spendable(&wallet).await.len(), 2 - tx.input.len());
    assert_eq!(
        wallet
            .clone()
            .rebroadcast_transaction(sent.to_string())
            .await,
        Err(OnchainWalletError::UtxoNotSpendable)
    );
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), rate(12))
            .await,
        Err(OnchainWalletError::UtxoNotSpendable)
    );
    assert_eq!(chain.broadcast_count(), 1);

    let result = prepared.clone().broadcast().await.unwrap();
    let bump = accepted(&result);
    let bump_tx = chain.last_broadcast();
    // It spends what the dropped one spends, so only one of the two can confirm, and it
    // pays the same recipient the same amount.
    assert!(inputs(&bump_tx).is_superset(&inputs(&tx)));
    assert_eq!(
        bump_tx
            .output
            .iter()
            .find(|output| output.script_pubkey == recipient_script())
            .unwrap()
            .value
            .to_sat(),
        40_000
    );
    assert!(fee_of(&chain, &bump_tx) > fee_of(&chain, &tx));
    assert_eq!(stored_rows(&wallet), "accepted:rbf:1");
    assert_eq!(
        pending(&wallet).await[0].replaces_txid,
        Some(sent.to_string())
    );
    assert_eq!(listed(&wallet).await.len(), 3);
    assert!(listed(&wallet).await.contains(&bump.to_string()));
    assert_eq!(wallet.held_for_test(), (0, 0));
}

#[tokio::test]
async fn a_new_send_that_spends_a_coin_of_a_dropped_one_conflicts_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, tx) = with_a_dropped_send(dir.path(), &chain, &[100_000]).await;
    let sent = tx.compute_txid();

    // The coins are free, so a new payment can spend them. It conflicts with the dropped
    // one, which is safe: only one of the two can confirm.
    let other = accepted(
        &wallet
            .clone()
            .send_all_to_address(recipient(), rate(5), None)
            .await
            .unwrap(),
    );
    assert!(inputs(&chain.last_broadcast()).is_superset(&inputs(&tx)));
    // The new one took the dropped one's place: it is the same payment, and the dropped
    // one is kept unlisted for as long as it could confirm.
    assert_eq!(stored_rows(&wallet), "accepted:send_all:1");
    assert_eq!(retired_rows(&wallet), 1);
    // The dropped one can no longer be sent or replaced: the wallet would double spend
    // its own payment.
    assert_eq!(
        wallet
            .clone()
            .rebroadcast_transaction(sent.to_string())
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), rate(20))
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    assert_eq!(chain.broadcast_count(), 2);

    // Its entry ends when the other confirms.
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send_all:1");
    chain.confirm(other);
    wallet.clone().sync().await.unwrap();
    assert_row_ends(&wallet, &chain).await;
}

#[tokio::test]
async fn a_dropped_send_the_server_has_again_is_tracked_again() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, tx) = with_a_dropped_send(dir.path(), &chain, &[100_000]).await;
    let sent = tx.compute_txid();

    // The server's mempool is back, or the transaction was relayed to it again.
    chain.add_tx(tx.clone());
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    assert!(listed(&wallet).await.contains(&sent.to_string()));
    assert_eq!(
        balance(&wallet).await.total_sats,
        100_000 - 40_000 - fee_of(&chain, &tx)
    );

    // It is protected like any send again: a history without it is not enough to drop it
    // while the server says it has the transaction.
    chain.drop_tx(sent);
    chain.lookup_says_known.store(true, Ordering::SeqCst);
    let lookups = chain.lookups.lock().unwrap().len();
    wallet.clone().sync().await.unwrap();
    assert!(chain.lookups.lock().unwrap()[lookups..].contains(&sent));
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    assert!(listed(&wallet).await.contains(&sent.to_string()));

    // A dropped one that confirms after all is settled too.
    chain.lookup_says_known.store(false, Ordering::SeqCst);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    chain.add_tx(tx);
    chain.confirm(sent);
    wallet.clone().sync().await.unwrap();
    assert_row_ends(&wallet, &chain).await;
    assert!(listed(&wallet).await.contains(&sent.to_string()));
}

#[tokio::test]
async fn only_a_dropped_broadcast_can_be_dismissed() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let dismiss = |txid: Txid| wallet.clone().dismiss_dropped_broadcast(txid.to_string());

    assert_eq!(
        dismiss(Txid::from_byte_array([7; 32])).await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    assert!(matches!(
        wallet
            .clone()
            .dismiss_dropped_broadcast("not a txid".into())
            .await,
        Err(OnchainWalletError::InvalidInput { .. })
    ));
    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), None)
            .await
            .unwrap(),
    );
    // A pending one still spends its coins: forgetting it would hide that.
    assert!(matches!(
        dismiss(sent).await,
        Err(OnchainWalletError::InvalidInput { .. })
    ));
    assert_eq!(stored_rows(&wallet), "accepted:send:1");

    chain.drop_tx(sent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    assert_eq!(dismiss(sent).await, Ok(()));
    assert_eq!(stored_rows(&wallet), "");
    assert!(pending(&wallet).await.is_empty());
    assert_eq!(
        dismiss(sent).await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    assert_eq!(
        wallet
            .clone()
            .rebroadcast_transaction(sent.to_string())
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    // Gone after a restart too, and the coin pays again.
    wallet.clone().stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    assert!(pending(&wallet).await.is_empty());
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(3), None)
            .await
            .unwrap(),
    );
}

#[tokio::test]
async fn a_lost_fee_bump_behind_its_listed_original_leaves_the_list_and_still_sets_the_fee() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let lost = txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(12))
            .await
            .unwrap(),
    );
    let lost_tx = chain.last_broadcast();
    assert_eq!(stored_rows(&wallet), "accepted:send:1,unknown:rbf:1");

    // The server lists the original: it is in front again, and the bump leaves the list.
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    assert_eq!(retired_rows(&wallet), 1);
    assert!(listed(&wallet).await.contains(&original.to_string()));
    assert!(!listed(&wallet).await.contains(&lost.to_string()));
    // It is not asked about, and cannot be sent again over the original.
    let lookups = chain.lookups.lock().unwrap().len();
    wallet.clone().sync().await.unwrap();
    assert_eq!(chain.lookups.lock().unwrap().len(), lookups);
    assert_eq!(
        wallet
            .clone()
            .rebroadcast_transaction(lost.to_string())
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );

    // A node may have kept the bump, so another one has to pay more than it does.
    let floor = named_rate(
        wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(12))
            .await,
    );
    assert_one_sat_per_vbyte_above(floor, rate_paid(&chain, &lost_tx));
    assert_eq!(wallet.held_for_test(), (0, 0));
    assert_eq!(chain.broadcast_count(), 2);
    accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), OnchainFeeRate { sat_per_kwu: floor })
            .await
            .unwrap(),
    );
    assert_eq!(stored_rows(&wallet), "accepted:rbf:1");
    assert!(!chain.has_tx(original));
}

#[tokio::test]
async fn a_lost_fee_bump_that_a_server_lists_after_all_is_tracked_again() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let bump = txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(12))
            .await
            .unwrap(),
    );
    let bump_tx = chain.last_broadcast();
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send:1");

    assert!(chain.relay(&bump_tx));
    wallet.clone().sync().await.unwrap();
    assert!(listed(&wallet).await.contains(&bump.to_string()));
    // The next sync finds the original behind a listed transaction of its payment.
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:rbf:1");
    assert!(listed(&wallet).await.contains(&bump.to_string()));
    assert!(!listed(&wallet).await.contains(&original.to_string()));
}

// ── Panics, holds and what a write carries ──────────────────────────────

#[tokio::test]
async fn a_panic_before_the_handover_frees_the_coins() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;

    chain.ping_panic.store(true, Ordering::SeqCst);
    let result = wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await;
    assert!(
        matches!(result, Err(OnchainWalletError::Internal { .. })),
        "{result:?}"
    );
    assert_eq!(wallet.held_for_test(), (0, 0));
    assert_eq!(spendable(&wallet).await.len(), 1);
    assert_eq!(stored_rows(&wallet), "");
    assert_eq!(chain.broadcast_count(), 0);

    // A prepared send stays prepared, like after any failure before the handover.
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .unwrap();
    chain.ping_panic.store(true, Ordering::SeqCst);
    let result = prepared.clone().broadcast().await;
    assert!(
        matches!(result, Err(OnchainWalletError::Internal { .. })),
        "{result:?}"
    );
    assert_eq!(wallet.held_for_test(), (1, 1));
    assert_eq!(chain.broadcast_count(), 0);
    accepted(&prepared.clone().broadcast().await.unwrap());
    assert_eq!(wallet.held_for_test(), (0, 0));

    // And in a rebroadcast nothing changes.
    chain.ping_panic.store(true, Ordering::SeqCst);
    let sent = chain.last_broadcast().compute_txid();
    let result = wallet
        .clone()
        .rebroadcast_transaction(sent.to_string())
        .await;
    assert!(
        matches!(result, Err(OnchainWalletError::Internal { .. })),
        "{result:?}"
    );
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
}

#[tokio::test]
async fn an_expired_prepared_send_hides_no_coin_from_the_reads() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[50_000]).await;
    let prepared = wallet
        .clone()
        .prepare_send_all_to_address(recipient(), rate(2), None)
        .await
        .unwrap();
    assert!(spendable(&wallet).await.is_empty());

    // Its time is over: the next call that looks at held coins drops it.
    wallet.set_prepared_ttl_for_test(0);
    assert_eq!(spendable(&wallet).await.len(), 1);
    let selection = wallet
        .clone()
        .select_utxos_with_algorithm(
            10_000,
            rate(2),
            OnchainCoinSelectionAlgorithm::LargestFirst,
            None,
        )
        .await
        .unwrap();
    assert_eq!(selection.len(), 1);
    assert_eq!(wallet.held_for_test(), (0, 0));
    assert_eq!(
        prepared.clone().broadcast().await,
        Err(OnchainWalletError::PreparedSendExpired)
    );
    assert_eq!(wallet.held_for_test(), (0, 0));
}

fn last_attempt_at(wallet: &OnchainWallet) -> u64 {
    wallet
        .store_for_test()
        .query_for_test("SELECT last_attempt_at FROM broadcasts")
        .parse()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_wait_before_a_drop_counts_from_the_end_of_the_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;

    // The server takes its time, as one on a phone's bad network does.
    chain.plan_broadcasts(&[FakeBroadcast::Lose, FakeBroadcast::Lose]);
    let (started, release) = pause_next_broadcast(&chain);
    let send = tokio::spawn(
        wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None),
    );
    wait_for(started).await;
    let at_start = last_attempt_at(&wallet);
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    release.send(()).unwrap();
    let sent = txid(&send.await.unwrap().unwrap());
    let at_end = last_attempt_at(&wallet);
    assert!(at_end >= at_start + 2, "{at_start} {at_end}");

    let (started, release) = pause_next_broadcast(&chain);
    let again = tokio::spawn(wallet.clone().rebroadcast_transaction(sent.to_string()));
    wait_for(started).await;
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    release.send(()).unwrap();
    again.await.unwrap().unwrap();
    assert!(last_attempt_at(&wallet) >= at_end + 2);
    assert_eq!(stored_rows(&wallet), "unknown:send:2");
}

#[tokio::test]
async fn a_send_stores_the_sync_time_an_earlier_failed_write_left_behind() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    {
        let store = wallet.store_for_test();
        let synced_at = || store.query_for_test("SELECT last_sync_at FROM accounts");
        store.execute_for_test("UPDATE accounts SET last_sync_at = 5");

        // A sync finds a payment and cannot store it.
        let address = wallet.clone().new_address().await.unwrap();
        chain.receive_confirmed(&address, 30_000);
        store.fail_writes(true);
        assert!(wallet.clone().sync().await.is_err());
        store.fail_writes(false);
        assert_eq!(synced_at(), "5");
        let changesets = store.query_for_test("SELECT count(*) FROM changesets");

        // The send's write carries the change set, the sync time that belongs to it and the
        // broadcast, in one transaction.
        accepted(
            &wallet
                .clone()
                .send_to_address(recipient(), 110_000, rate(2), None)
                .await
                .unwrap(),
        );
        assert_ne!(synced_at(), "5");
        assert_ne!(
            store.query_for_test("SELECT count(*) FROM changesets"),
            changesets
        );
    }
    wallet.clone().stop().await.unwrap();
    let reopened = open(dir.path(), &chain);
    assert_eq!(stored_rows(&reopened), "accepted:send:1");
    assert_eq!(listed(&reopened).await.len(), 3);
}

#[tokio::test]
async fn what_a_send_does_to_the_pending_transactions_is_reported_with_its_write() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000]).await;
    let short = |txid: Txid| txid.to_string()[..6].to_string();

    // A send that cannot be stored reports nothing.
    wallet.store_for_test().fail_writes(true);
    assert!(wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .is_err());
    wallet.store_for_test().fail_writes(false);
    assert_eq!(wallet.send_effects_for_test(), Vec::<String>::new());

    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );
    chain.plan_broadcasts(&[FakeBroadcast::Reject(Rejection::FeeTooLow)]);
    let refused = txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), rate(8))
            .await
            .unwrap(),
    );
    let bump = accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), rate(10))
            .await
            .unwrap(),
    );
    assert_eq!(
        wallet.send_effects_for_test(),
        vec![
            format!("added {}", short(sent)),
            format!("replaced {} by {}", short(sent), short(refused)),
            format!("evicted {} restored {}", short(refused), short(sent)),
            format!("replaced {} by {}", short(sent), short(bump)),
        ]
    );
}

// ── Checks that only one line guards ────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sync_planned_before_a_rebroadcast_does_not_drop_the_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    chain.plan_broadcasts(&[FakeBroadcast::Lose, FakeBroadcast::Lose]);
    let sent = txid(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );

    // The sync takes its requests, and then waits for the server.
    let (started_tx, started_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    *chain.pause.lock().unwrap() = Some((started_tx, release_rx));
    let sync = tokio::spawn(wallet.clone().sync());
    wait_for(started_rx).await;
    // Meanwhile the transaction is handed over again. That attempt is over when the
    // sync's answer comes, and the answer is from before it.
    wallet
        .clone()
        .rebroadcast_transaction(sent.to_string())
        .await
        .unwrap();
    release_tx.send(()).unwrap();
    sync.await.unwrap().unwrap();
    assert_eq!(stored_rows(&wallet), "unknown:send:2");
    assert!(listed(&wallet).await.contains(&sent.to_string()));

    // The next sync knows of the attempt and may drop it.
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:2");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sync_during_a_rebroadcast_does_not_drop_the_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let sent = txid(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );

    let (started, release) = pause_next_broadcast(&chain);
    let again = tokio::spawn(wallet.clone().rebroadcast_transaction(sent.to_string()));
    wait_for(started).await;
    // The server does not have it yet, the wait is over and the sync knows of the attempt:
    // only that it is on its way keeps it.
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "unknown:send:2");
    assert!(listed(&wallet).await.contains(&sent.to_string()));
    release.send(()).unwrap();
    assert_eq!(resent(&again.await.unwrap().unwrap()), sent);
    assert_eq!(stored_rows(&wallet), "accepted:send:2");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_accepted_fee_bump_is_in_front_whatever_a_sync_did_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );

    let (started, release) = pause_next_broadcast(&chain);
    let bump = tokio::spawn(
        wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(10)),
    );
    wait_for(started).await;
    // The server still lists the original. What it says of it is older than the bump
    // that is on its way, so the sync leaves the bump in front.
    wallet.clone().sync().await.unwrap();
    assert!(!listed(&wallet).await.contains(&original.to_string()));

    release.send(()).unwrap();
    let bump = accepted(&bump.await.unwrap().unwrap());
    // No sync since: the answer alone puts the replacement in front.
    assert!(listed(&wallet).await.contains(&bump.to_string()));
    assert!(!listed(&wallet).await.contains(&original.to_string()));
    assert_eq!(stored_rows(&wallet), "accepted:rbf:1");
}

#[tokio::test]
async fn a_prepared_send_whose_coin_another_pending_transaction_spends_is_not_broadcast() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[50_000, 20_000]).await;
    let coins = spendable(&wallet).await;
    let big = coins.iter().find(|coin| coin.value_sats == 50_000).unwrap();
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), 30_000, rate(2), Some(vec![outpoint(big)]))
        .await
        .unwrap();

    // Another device with the same seed spends the coin. Its payment is not confirmed:
    // sending this one would be an attempt to double spend it.
    chain.spend(
        OutPoint::new(big.txid.parse().unwrap(), big.vout),
        &[(&recipient(), 49_000)],
    );
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        prepared.clone().broadcast().await,
        Err(OnchainWalletError::InputsAlreadySpent)
    );
    assert_eq!(chain.broadcast_count(), 0);
    assert_eq!(stored_rows(&wallet), "");
    assert_eq!(wallet.held_for_test(), (0, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_writes_the_outcome_a_failed_write_left_behind() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let store = wallet.store_for_test();
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let sent = txid(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );
    // The server has it after all, and the store cannot take the news.
    let (started, release) = pause_next_broadcast(&chain);
    let again = tokio::spawn(wallet.clone().rebroadcast_transaction(sent.to_string()));
    wait_for(started).await;
    store.fail_writes(true);
    release.send(()).unwrap();
    assert_eq!(resent(&again.await.unwrap().unwrap()), sent);
    assert_eq!(stored_rows(&wallet), "unknown:send:2");
    assert_eq!(
        pending(&wallet).await[0].state,
        OnchainBroadcastState::Accepted
    );

    store.fail_writes(false);
    wallet.clone().stop().await.unwrap();
    assert_eq!(
        store.query_for_test("SELECT state || ':' || attempts FROM broadcasts"),
        "accepted:2"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_send_without_an_answer_does_not_touch_another_send() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000]).await;
    let connects = chain.connects.load(Ordering::SeqCst);

    // The second send is built first, so the two spend one confirmed coin each.
    let prepared = wallet
        .clone()
        .prepare_send_to_address(address_of(0xcd), 30_000, rate(2), None)
        .await
        .unwrap();
    // The first send waits for an answer that never comes.
    chain.plan_broadcasts(&[FakeBroadcast::Accept, FakeBroadcast::Lose]);
    let (started, release) = pause_next_broadcast(&chain);
    let slow = tokio::spawn(
        wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None),
    );
    wait_for(started).await;
    // The second one goes out meanwhile, on its own connection, and gets its own answer.
    accepted(&prepared.clone().broadcast().await.unwrap());
    release.send(()).unwrap();
    let lost = slow.await.unwrap().unwrap();
    assert!(matches!(lost, OnchainSendResult::Unknown { .. }));
    assert_eq!(chain.broadcast_count(), 2);
    // The lost answer says nothing about the connection syncs use.
    wallet.clone().sync().await.unwrap();
    assert_eq!(chain.connects.load(Ordering::SeqCst), connects);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_of_a_transaction_the_server_lists_frees_nothing() {
    for reply in [
        FakeBroadcast::Reject(Rejection::MissingInputs),
        FakeBroadcast::Lose,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded(dir.path(), &chain, &[100_000]).await;
        wallet.set_eviction_grace_for_test(0);

        chain.plan_broadcasts(&[reply]);
        let (started, release) = pause_next_broadcast(&chain);
        let send = tokio::spawn(
            wallet
                .clone()
                .send_to_address(recipient(), 40_000, rate(2), None),
        );
        wait_for(started).await;
        // A first copy got through, as when something between the wallet and the node
        // sends twice, and a sync sees it before the answer to the second copy comes:
        // "inputs spent", by the first.
        let tx = chain.last_broadcast();
        let sent = chain.add_tx(tx.clone());
        wallet.clone().sync().await.unwrap();
        assert_eq!(stored_rows(&wallet), "accepted:send:1");

        release.send(()).unwrap();
        let result = send.await.unwrap().unwrap();
        assert_eq!(
            result,
            OnchainSendResult::Accepted {
                txid: sent.to_string(),
                fee_sats: fee_of(&chain, &tx),
            }
        );
        assert_eq!(stored_rows(&wallet), "accepted:send:1");
        assert!(listed(&wallet).await.contains(&sent.to_string()));
        assert_eq!(
            balance(&wallet).await.total_sats,
            60_000 - fee_of(&chain, &tx)
        );
    }
}

#[tokio::test]
async fn a_payment_from_several_address_types_takes_the_cheapest_coins_not_the_largest() {
    use OnchainAddressType::{Legacy, NativeSegwit, Taproot};
    let kinds = |coins: &[OnchainWalletUtxo], taken: Vec<OnchainOutPoint>| {
        taken
            .iter()
            .map(|input| {
                coins
                    .iter()
                    .find(|coin| outpoint(coin) == *input)
                    .map(|coin| coin.account.address_type)
                    .unwrap()
            })
            .collect::<Vec<_>>()
    };
    for sat_per_vbyte in [1, 10, 50, 200] {
        // The largest coin is the dearest to spend.
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = open_mixed(dir.path(), &chain);
        fund_type(&wallet, &chain, Legacy, 1_000_000).await;
        fund_type(&wallet, &chain, NativeSegwit, 500_000).await;
        fund_type(&wallet, &chain, Taproot, 400_000).await;
        wallet.clone().sync().await.unwrap();
        let coins = spendable(&wallet).await;
        let mut alone = Vec::new();
        for coin in &coins {
            let fee = wallet
                .clone()
                .calculate_total_fee(
                    recipient(),
                    20_000,
                    rate(sat_per_vbyte),
                    Some(vec![outpoint(coin)]),
                )
                .await
                .unwrap();
            alone.push(fee);
        }
        let prepared = wallet
            .clone()
            .prepare_send_to_address(recipient(), 20_000, rate(sat_per_vbyte), None)
            .await
            .unwrap();
        assert_eq!(
            kinds(&coins, prepared.inputs()),
            vec![Taproot],
            "at {sat_per_vbyte} sat/vB"
        );
        assert_eq!(
            Some(prepared.mining_fee_sats()),
            alone.iter().min().copied()
        );
        assert!(alone.iter().max().copied().unwrap() > prepared.mining_fee_sats() * 3 / 2);
        prepared.cancel().await.unwrap();
    }

    // Three taproot coins cost less than the two legacy coins that hold more each.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open_mixed(dir.path(), &chain);
    for sats in [60_000, 50_000] {
        fund_type(&wallet, &chain, Legacy, sats).await;
    }
    for _ in 0..3 {
        fund_type(&wallet, &chain, Taproot, 30_000).await;
    }
    wallet.clone().sync().await.unwrap();
    let coins = spendable(&wallet).await;
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), 70_000, rate(10), None)
        .await
        .unwrap();
    assert_eq!(
        kinds(&coins, prepared.inputs()),
        vec![Taproot, Taproot, Taproot]
    );
    let fee = prepared.mining_fee_sats();
    prepared.cancel().await.unwrap();
    assert_eq!(
        wallet
            .clone()
            .calculate_total_fee(recipient(), 70_000, rate(10), None)
            .await,
        Ok(fee)
    );
    // An amount one type cannot pay alone is paid from the coins that bring most.
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), 150_000, rate(10), None)
        .await
        .unwrap();
    assert_eq!(prepared.inputs().len(), 4);
    prepared.cancel().await.unwrap();
}
