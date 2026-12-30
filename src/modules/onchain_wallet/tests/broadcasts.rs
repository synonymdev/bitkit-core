//! What the wallet tells the caller about a broadcast, what it stores, and how a sync
//! settles the broadcasts it tracks, against the fake server.

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use bitcoin::{OutPoint, Txid};

use super::super::errors::OnchainWalletError;
use super::super::types::*;
use super::super::wallet::OnchainWallet;
use super::send::*;
use super::support::*;

use OnchainBroadcastRejection as Rejection;

fn sync_time(wallet: &OnchainWallet) -> String {
    wallet
        .store_for_test()
        .query_for_test("SELECT COALESCE(MAX(last_sync_at), 0) FROM accounts")
}

/// The stored rows in the order of their text: rows made in the same second have no other.
fn rows_sorted(wallet: &OnchainWallet) -> String {
    let rows = stored_rows(wallet);
    let mut rows: Vec<&str> = rows.split(',').collect();
    rows.sort_unstable();
    rows.join(",")
}

async fn send(wallet: &Arc<OnchainWallet>, address: String, sats: u64) -> OnchainSendResult {
    at_the_rate_named(rate(1), |rate| {
        wallet
            .clone()
            .send_to_address(address.clone(), sats, rate, None)
    })
    .await
    .unwrap()
}

// ── What the caller is told ─────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_that_arrives_after_a_stop_is_not_passed_on_as_one() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;

    chain.plan_broadcasts(&[FakeBroadcast::Reject(Rejection::FeeTooLow)]);
    let (started, release) = pause_next_broadcast(&chain);
    let sending = tokio::spawn(
        wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None),
    );
    wait_for(started).await;
    wallet.clone().stop().await.unwrap();
    release.send(()).unwrap();
    let result = sending.await.unwrap().unwrap();
    // The wallet could not take the transaction back, so it is still there.
    assert!(
        matches!(result, OnchainSendResult::Unknown { .. }),
        "{result:?}"
    );

    let reopened = open(dir.path(), &chain);
    assert_eq!(stored_rows(&reopened), "unknown:send:1");
    assert!(listed(&reopened).await.contains(&txid(&result).to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_whose_write_failed_leaves_the_store_and_the_wallet_agreeing() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let store = wallet.store_for_test();

    chain.plan_broadcasts(&[FakeBroadcast::Reject(Rejection::FeeTooLow)]);
    let (started, release) = pause_next_broadcast(&chain);
    let sending = tokio::spawn(
        wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None),
    );
    wait_for(started).await;
    store.fail_writes(true);
    release.send(()).unwrap();
    let result = sending.await.unwrap().unwrap();
    assert!(
        matches!(result, OnchainSendResult::Unknown { .. }),
        "{result:?}"
    );
    let sent = txid(&result).to_string();
    assert!(listed(&wallet).await.contains(&sent));

    // The next write, whatever call makes it, stores nothing that takes the
    // transaction out while its row stays.
    store.fail_writes(false);
    wallet.clone().new_address().await.unwrap();
    assert_eq!(stored_rows(&wallet), "unknown:send:1");
    let (_copy, crashed) = open_copy_of(dir.path(), &chain);
    assert_eq!(stored_rows(&crashed), "unknown:send:1");
    assert!(listed(&crashed).await.contains(&sent));
    assert_eq!(balance(&crashed).await, balance(&wallet).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_during_a_rebroadcast_of_the_same_transaction_frees_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);

    // The first attempt is refused while the rebroadcast still waits for its answer.
    chain.plan_broadcasts(&[
        FakeBroadcast::Reject(Rejection::MissingInputs),
        FakeBroadcast::Accept,
    ]);
    let (first_started, first_release) = pause_next_broadcast(&chain);
    let sending = tokio::spawn(
        wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None),
    );
    wait_for(first_started).await;
    let sent = pending(&wallet).await[0].txid.clone();

    let (second_started, second_release) = pause_next_broadcast(&chain);
    let resending = tokio::spawn(wallet.clone().rebroadcast_transaction(sent.clone()));
    wait_for(second_started).await;
    assert_eq!(stored_rows(&wallet), "unknown:send:2");

    // The first attempt ends, refused: "inputs missing", by its own other copy maybe.
    first_release.send(()).unwrap();
    let result = sending.await.unwrap().unwrap();
    assert!(
        matches!(result, OnchainSendResult::Unknown { .. }),
        "{result:?}"
    );
    assert!(listed(&wallet).await.contains(&sent));

    // The other attempt still runs, so a sync does not drop the transaction either.
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "unknown:send:2");
    assert!(listed(&wallet).await.contains(&sent));

    second_release.send(()).unwrap();
    resent(&resending.await.unwrap().unwrap());
    assert_eq!(stored_rows(&wallet), "accepted:send:2");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_after_another_attempt_ended_frees_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;

    chain.plan_broadcasts(&[
        FakeBroadcast::Lose,
        FakeBroadcast::Reject(Rejection::MissingInputs),
    ]);
    let (started, release) = pause_next_broadcast(&chain);
    let sending = tokio::spawn(
        wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None),
    );
    wait_for(started).await;
    let sent = pending(&wallet).await[0].txid.clone();
    // A rebroadcast runs to its end, without an answer, while the first attempt waits.
    assert!(matches!(
        wallet.clone().rebroadcast_transaction(sent.clone()).await,
        Ok(OnchainRebroadcastResult::Unknown { .. })
    ));
    release.send(()).unwrap();
    let result = sending.await.unwrap().unwrap();
    assert!(
        matches!(result, OnchainSendResult::Unknown { .. }),
        "{result:?}"
    );
    assert_eq!(stored_rows(&wallet), "unknown:send:2");
    assert!(listed(&wallet).await.contains(&sent));
}

// ── One write ───────────────────────────────────────────────────────────

#[tokio::test]
async fn any_write_stores_everything_a_failed_write_left_behind() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let synced_before = sync_time(&wallet);
    chain.plan_broadcasts(&[FakeBroadcast::AcceptAndLoseReply]);
    let sent = txid(&send(&wallet, recipient(), 40_000).await);
    assert_eq!(stored_rows(&wallet), "unknown:send:1");

    // The sync finds the transaction at the server and cannot store that.
    let store = wallet.store_for_test();
    store.fail_writes(true);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(matches!(
        wallet.clone().sync().await,
        Err(OnchainWalletError::Persistence { .. })
    ));
    assert_eq!(
        pending(&wallet).await[0].state,
        OnchainBroadcastState::Accepted
    );
    assert_eq!(stored_rows(&wallet), "unknown:send:1");
    assert_eq!(sync_time(&wallet), synced_before);

    // An address is all the next call asks for. Its write carries the update, the sync
    // time and the row together.
    store.fail_writes(false);
    wallet.clone().new_address().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    assert_ne!(sync_time(&wallet), synced_before);
    drop(store);
    wallet.clone().stop().await.unwrap();
    let reopened = open(dir.path(), &chain);
    assert_eq!(stored_rows(&reopened), "accepted:send:1");
    assert!(listed(&reopened).await.contains(&sent.to_string()));
}

#[tokio::test]
async fn a_send_that_was_not_stored_leaves_no_row_for_a_later_write() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let store = wallet.store_for_test();
    store.fail_writes(true);
    assert!(matches!(
        wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), None)
            .await,
        Err(OnchainWalletError::Persistence { .. })
    ));
    assert_eq!(chain.broadcast_count(), 0);
    store.fail_writes(false);
    wallet.clone().new_address().await.unwrap();
    assert_eq!(stored_rows(&wallet), "");
    assert!(pending(&wallet).await.is_empty());
    assert_eq!(spendable(&wallet).await.len(), 1);
}

#[tokio::test]
async fn a_rebroadcast_that_was_not_stored_leaves_the_row_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, tx) = with_a_dropped_send(dir.path(), &chain, &[100_000]).await;
    let sent = tx.compute_txid().to_string();
    let store = wallet.store_for_test();
    store.fail_writes(true);
    assert!(matches!(
        wallet.clone().rebroadcast_transaction(sent.clone()).await,
        Err(OnchainWalletError::Persistence { .. })
    ));
    assert_eq!(chain.broadcast_count(), 1);
    let rows = pending(&wallet).await;
    assert_eq!(
        (rows[0].state, rows[0].attempts),
        (OnchainBroadcastState::Dropped, 1)
    );
    assert!(!listed(&wallet).await.contains(&sent));
    store.fail_writes(false);
    wallet.clone().new_address().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    assert_eq!(spendable(&wallet).await.len(), 1);
}

#[tokio::test]
async fn rows_are_brought_in_line_with_the_wallets_when_the_wallet_opens() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000]).await;
    let kept = accepted(&send(&wallet, recipient(), 40_000).await);
    // A store as an older build could leave it: the row says dropped, the wallets count
    // the transaction.
    wallet
        .store_for_test()
        .execute_for_test("UPDATE broadcasts SET state = 'dropped'");
    wallet.clone().stop().await.unwrap();

    let reopened = open(dir.path(), &chain);
    assert_eq!(stored_rows(&reopened), "unknown:send:1");
    assert!(listed(&reopened).await.contains(&kept.to_string()));
}

// ── Lookups ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_child_of_a_cancelled_incoming_payment_leaves_the_balance() {
    for cannot_tell in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = open(dir.path(), &chain);
        wallet.set_eviction_grace_for_test(0);
        let address = wallet.clone().new_address().await.unwrap();
        let incoming = chain.receive(&address, 100_000);
        wallet.clone().sync().await.unwrap();
        let child = accepted(
            &wallet
                .clone()
                .accelerate_by_cpfp(incoming.to_string(), Some(rate(5)), None)
                .await
                .unwrap(),
        );
        assert_ne!(balance(&wallet).await.total_sats, 0);

        // The sender replaces the payment. The child is gone with it. A server asked for
        // the child by its id may still answer from its cache; its histories do not.
        chain
            .lookup_cannot_tell
            .store(cannot_tell, Ordering::SeqCst);
        chain.drop_tx(incoming);
        assert!(!chain.has_tx(child));
        wallet.clone().sync().await.unwrap();
        assert_eq!(balance(&wallet).await.total_sats, 0, "{cannot_tell}");
        assert_eq!(stored_rows(&wallet), "dropped:cpfp:1");
        let now = listed(&wallet).await;
        assert!(!now.contains(&incoming.to_string()) && !now.contains(&child.to_string()));
    }
}

#[tokio::test]
async fn a_server_that_cannot_tell_does_not_drop_a_transaction_whose_parent_stands() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let sent = accepted(&send(&wallet, recipient(), 40_000).await);
    chain.lookup_cannot_tell.store(true, Ordering::SeqCst);
    chain.drop_tx(sent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    assert!(listed(&wallet).await.contains(&sent.to_string()));
    chain.lookup_cannot_tell.store(false, Ordering::SeqCst);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
}

/// A wallet with `count` payments, each behind a fee bump whose answer was lost, and a
/// server that has neither. Returns the payments: the wallets count the bumps, so no
/// request of theirs covers the originals.
async fn behind_lost_bumps(
    dir: &std::path::Path,
    chain: &Arc<FakeChain>,
    count: usize,
) -> (Arc<OnchainWallet>, HashSet<Txid>) {
    let coins = vec![100_000; count];
    let wallet = funded(dir, chain, &coins).await;
    wallet.set_eviction_grace_for_test(0);
    let mut originals = HashSet::new();
    for n in 0..count {
        let coin = spendable(&wallet).await[0].clone();
        let sent = accepted(
            &wallet
                .clone()
                .send_to_address(
                    address_of(n as u8 + 1),
                    40_000,
                    rate(1),
                    Some(vec![outpoint(&coin)]),
                )
                .await
                .unwrap(),
        );
        chain.plan_broadcasts(&[FakeBroadcast::Lose]);
        let bump = wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), rate(10))
            .await
            .unwrap();
        assert!(matches!(bump, OnchainSendResult::Unknown { .. }));
        chain.drop_tx(sent);
        originals.insert(sent);
    }
    chain.lookups.lock().unwrap().clear();
    (wallet, originals)
}

#[tokio::test]
async fn a_dead_connection_ends_the_lookups_of_a_sync() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, originals) = behind_lost_bumps(dir.path(), &chain, 4).await;
    *chain.lookup_failure.lock().unwrap() = Some(OnchainWalletError::Timeout);
    wallet.clone().sync().await.unwrap();
    // One timeout, not one per transaction.
    assert_eq!(chain.lookups.lock().unwrap().len(), 1);
    assert_eq!(pending(&wallet).await.len(), 8);

    *chain.lookup_failure.lock().unwrap() = None;
    chain.lookups.lock().unwrap().clear();
    wallet.clone().sync().await.unwrap();
    let asked: HashSet<Txid> = chain.lookups.lock().unwrap().iter().copied().collect();
    assert!(originals.is_subset(&asked));
}

#[tokio::test]
async fn a_sync_asks_about_a_few_transactions_and_the_next_about_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, originals) = behind_lost_bumps(dir.path(), &chain, 25).await;
    // The server keeps saying it has them, so they stay to be asked about.
    chain.lookup_says_known.store(true, Ordering::SeqCst);
    wallet.clone().sync().await.unwrap();
    let first: Vec<Txid> = chain.lookups.lock().unwrap().clone();
    assert_eq!(first.len(), 20);
    wallet.clone().sync().await.unwrap();
    let all: HashSet<Txid> = chain.lookups.lock().unwrap().iter().copied().collect();
    assert_eq!(chain.lookups.lock().unwrap().len(), 40);
    // None twice, and by then every payment was asked about.
    assert_eq!(all.len(), 40);
    wallet.clone().sync().await.unwrap();
    let all: HashSet<Txid> = chain.lookups.lock().unwrap().iter().copied().collect();
    assert!(originals.is_subset(&all));
}

#[tokio::test]
async fn a_broadcast_with_no_outcome_can_be_dismissed_after_a_long_time_only() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let before = balance(&wallet).await;
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let lost = send(&wallet, recipient(), 40_000).await;
    let sent = txid(&lost).to_string();
    assert!(matches!(lost, OnchainSendResult::Unknown { .. }));
    // The server cannot say what became of it, sync after sync.
    chain.lookup_cannot_tell.store(true, Ordering::SeqCst);
    wallet.set_eviction_grace_for_test(0);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "unknown:send:1");

    assert!(matches!(
        wallet.clone().dismiss_dropped_broadcast(sent.clone()).await,
        Err(OnchainWalletError::InvalidInput { .. })
    ));
    assert!(listed(&wallet).await.contains(&sent));

    // A write that fails dismisses nothing.
    wallet.set_unknown_dismiss_age_for_test(0);
    let store = wallet.store_for_test();
    store.fail_writes(true);
    assert!(matches!(
        wallet.clone().dismiss_dropped_broadcast(sent.clone()).await,
        Err(OnchainWalletError::Persistence { .. })
    ));
    assert!(listed(&wallet).await.contains(&sent));
    assert_eq!(pending(&wallet).await.len(), 1);
    store.fail_writes(false);
    drop(store);

    assert_eq!(
        wallet.clone().dismiss_dropped_broadcast(sent.clone()).await,
        Ok(())
    );
    assert!(!listed(&wallet).await.contains(&sent));
    assert_eq!(balance(&wallet).await, before);
    assert_eq!(stored_rows(&wallet), "");
    wallet.clone().stop().await.unwrap();
    let reopened = open(dir.path(), &chain);
    assert!(!listed(&reopened).await.contains(&sent));
    assert_eq!(balance(&reopened).await, before);
}

// ── Clocks ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_clock_set_back_does_not_hide_what_the_server_says() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, tx) = with_a_dropped_send(dir.path(), &chain, &[100_000]).await;
    let sent = tx.compute_txid();
    let dropped_at = chain.clock();

    // The server has it again, at a time before the one it was dropped at.
    chain.add_tx(tx);
    chain.set_clock(dropped_at - 1_000);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    assert!(listed(&wallet).await.contains(&sent.to_string()));
    // Only its change is left to spend.
    assert!(spendable(&wallet)
        .await
        .iter()
        .all(|coin| coin.txid == sent.to_string()));

    // And loses it again, still before the time it was last seen at.
    chain.drop_tx(sent);
    chain.set_clock(dropped_at - 2_000);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    assert!(!listed(&wallet).await.contains(&sent.to_string()));
    assert_eq!(spendable(&wallet).await.len(), 1);
}

// ── A new send after a drop ─────────────────────────────────────────────

fn dropped_error(tx: &bitcoin::Transaction) -> OnchainWalletError {
    OnchainWalletError::DroppedBroadcastPaysAddress {
        txid: tx.compute_txid().to_string(),
    }
}

#[tokio::test]
async fn a_new_payment_to_the_address_of_a_dropped_one_spends_one_of_its_coins() {
    // Whatever the selection would pick, with coins of many sizes.
    for round in 0..12u64 {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let coins: Vec<u64> = (0..6).map(|n| 45_000 + 7_000 * ((n + round) % 6)).collect();
        let (wallet, dropped) = with_a_dropped_send(dir.path(), &chain, &coins).await;
        let amount = 20_000 + 9_000 * round;
        let sent = accepted(&send(&wallet, recipient(), amount).await);
        let tx = chain.tx(sent).unwrap();
        assert!(
            !inputs(&tx).is_disjoint(&inputs(&dropped)),
            "round {round}: both could confirm"
        );
    }
}

#[tokio::test]
async fn a_send_that_cannot_spend_a_coin_of_the_dropped_payment_names_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, dropped) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;
    let dropped_coins = inputs(&dropped);
    let coins = spendable(&wallet).await;
    let other: Vec<OnchainOutPoint> = coins
        .iter()
        .filter(|coin| {
            !dropped_coins.contains(&OutPoint::new(coin.txid.parse().unwrap(), coin.vout))
        })
        .map(outpoint)
        .collect();
    assert_eq!(other.len(), 1);

    // Named coins without one of its coins: a payment, a quote and a send of everything.
    assert_eq!(
        wallet
            .clone()
            .send_to_address(recipient(), 30_000, rate(1), Some(other.clone()))
            .await,
        Err(dropped_error(&dropped))
    );
    assert_eq!(
        wallet
            .clone()
            .calculate_total_fee(recipient(), 30_000, rate(1), Some(other.clone()))
            .await,
        Err(dropped_error(&dropped))
    );
    assert_eq!(
        wallet
            .clone()
            .send_all_to_address(recipient(), rate(1), Some(other.clone()))
            .await,
        Err(dropped_error(&dropped))
    );
    assert_eq!(chain.broadcast_count(), 1);
    // Another address is not held back.
    let elsewhere = wallet
        .clone()
        .prepare_send_to_address(address_of(0xcd), 30_000, rate(1), Some(other.clone()))
        .await
        .unwrap();

    accepted(&elsewhere.clone().broadcast().await.unwrap());
}

#[tokio::test]
async fn a_held_or_missing_coin_of_the_dropped_payment_refuses_the_send() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, dropped) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;
    let dropped_coin = *inputs(&dropped).iter().next().unwrap();
    let held = OnchainOutPoint {
        txid: dropped_coin.txid.to_string(),
        vout: dropped_coin.vout,
    };
    // Another prepared send holds the coin.
    let holder = at_the_rate_named(rate(1), |rate| {
        wallet.clone().prepare_send_to_address(
            address_of(0xcd),
            30_000,
            rate,
            Some(vec![held.clone()]),
        )
    })
    .await
    .unwrap();
    assert_eq!(
        wallet
            .clone()
            .send_to_address(recipient(), 30_000, rate(1), None)
            .await,
        Err(dropped_error(&dropped))
    );
    assert_eq!(
        wallet
            .clone()
            .send_all_to_address(recipient(), rate(1), None)
            .await,
        Err(dropped_error(&dropped))
    );
    // The app's answers: send it again, replace it, or give it up.
    holder.cancel().await.unwrap();
    let sent = accepted(
        &at_the_rate_named(rate(1), |rate| {
            wallet.clone().send_all_to_address(recipient(), rate, None)
        })
        .await
        .unwrap(),
    );
    assert!(inputs(&chain.tx(sent).unwrap()).contains(&dropped_coin));
}

#[tokio::test]
async fn a_send_prepared_before_the_drop_is_checked_again_when_it_is_broadcast() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let first = accepted(&send(&wallet, recipient(), 40_000).await);
    let dropped = chain.last_broadcast();
    // A second payment to the same address, built on another coin while the first was
    // pending.
    let other: Vec<OnchainOutPoint> = spendable(&wallet)
        .await
        .iter()
        .filter(|coin| coin.is_confirmed)
        .map(outpoint)
        .collect();
    let second = wallet
        .clone()
        .prepare_send_to_address(recipient(), 30_000, rate(1), Some(other))
        .await
        .unwrap();
    chain.drop_tx(first);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");

    assert_eq!(
        second.clone().broadcast().await,
        Err(dropped_error(&dropped))
    );
    assert_eq!(chain.broadcast_count(), 1);
    assert_eq!(wallet.held_for_test(), (0, 0));
}

#[tokio::test]
async fn a_child_that_pays_the_address_of_a_dropped_payment_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, dropped) = with_a_dropped_send(dir.path(), &chain, &[100_000]).await;
    let address = wallet.clone().new_address().await.unwrap();
    let incoming = chain.receive(&address, 50_000);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        wallet
            .clone()
            .accelerate_by_cpfp(incoming.to_string(), Some(rate(5)), Some(recipient()))
            .await,
        Err(dropped_error(&dropped))
    );
    // To the wallet itself, or to another address, it goes out.
    accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(incoming.to_string(), Some(rate(5)), Some(address_of(0xcd)))
            .await
            .unwrap(),
    );
}

#[tokio::test]
async fn a_dismissed_or_followed_up_dropped_payment_holds_nothing_back() {
    // Dismissed: the user gave it up.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, dropped) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;
    let dropped_coins = inputs(&dropped);
    let other: Vec<OnchainOutPoint> = spendable(&wallet)
        .await
        .iter()
        .filter(|coin| {
            !dropped_coins.contains(&OutPoint::new(coin.txid.parse().unwrap(), coin.vout))
        })
        .map(outpoint)
        .collect();
    wallet
        .clone()
        .dismiss_dropped_broadcast(dropped.compute_txid().to_string())
        .await
        .unwrap();
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 30_000, rate(1), Some(other))
            .await
            .unwrap(),
    );

    // Followed up: a payment to the address took one of its coins, so a further payment
    // there is one the user means to make.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, dropped) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;
    let follow_up = accepted(&send(&wallet, recipient(), 30_000).await);
    assert!(!inputs(&chain.tx(follow_up).unwrap()).is_disjoint(&inputs(&dropped)));
    let further = accepted(&send(&wallet, recipient(), 20_000).await);
    assert!(chain.has_tx(follow_up) && chain.has_tx(further));
    // The follow-up took the dropped one's place in the list.
    assert_eq!(pending(&wallet).await.len(), 2);
    assert_eq!(retired_rows(&wallet), 1);
}

// ── Dropped parents ─────────────────────────────────────────────────────

#[tokio::test]
async fn a_dropped_child_is_not_sent_again_while_its_parent_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let parent = accepted(&send(&wallet, recipient(), 40_000).await);
    let child = accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(rate(5)), None)
            .await
            .unwrap(),
    );
    chain.drop_tx(parent);
    assert!(!chain.has_tx(child));
    wallet.clone().sync().await.unwrap();
    assert_eq!(rows_sorted(&wallet), "dropped:cpfp:1,dropped:send:1");
    let before = (balance(&wallet).await, listed(&wallet).await);
    let broadcasts = chain.broadcast_count();

    let parent_dropped = OnchainWalletError::ParentTransactionDropped {
        parent_txid: parent.to_string(),
    };
    assert_eq!(
        wallet
            .clone()
            .rebroadcast_transaction(child.to_string())
            .await,
        Err(parent_dropped.clone())
    );
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(child.to_string(), rate(20))
            .await,
        Err(parent_dropped)
    );
    assert_eq!(chain.broadcast_count(), broadcasts);
    assert_eq!((balance(&wallet).await, listed(&wallet).await), before);

    // The parent first, then the child.
    resent(
        &wallet
            .clone()
            .rebroadcast_transaction(parent.to_string())
            .await
            .unwrap(),
    );
    resent(
        &wallet
            .clone()
            .rebroadcast_transaction(child.to_string())
            .await
            .unwrap(),
    );
    assert_eq!(rows_sorted(&wallet), "accepted:cpfp:2,accepted:send:2");
}

#[tokio::test]
async fn a_dropped_child_whose_parents_coin_was_spent_is_refused_and_then_settled() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let parent = accepted(&send(&wallet, recipient(), 40_000).await);
    let child = accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(rate(5)), None)
            .await
            .unwrap(),
    );
    chain.drop_tx(parent);
    wallet.clone().sync().await.unwrap();
    // Another payment takes the freed coin, as a replacement of the dropped parent.
    let other = accepted(
        &at_the_rate_named(rate(3), |rate| {
            wallet
                .clone()
                .send_to_address(address_of(0xcd), 30_000, rate, None)
        })
        .await
        .unwrap(),
    );
    let before = (balance(&wallet).await, listed(&wallet).await);
    let broadcasts = chain.broadcast_count();

    for gone in [parent, child] {
        assert_eq!(
            wallet
                .clone()
                .rebroadcast_transaction(gone.to_string())
                .await,
            Err(OnchainWalletError::InputsAlreadySpent)
        );
        assert_eq!(
            wallet
                .clone()
                .bump_fee_by_rbf(gone.to_string(), rate(20))
                .await,
            Err(OnchainWalletError::InputsAlreadySpent)
        );
    }
    assert_eq!(chain.broadcast_count(), broadcasts);
    assert_eq!((balance(&wallet).await, listed(&wallet).await), before);
    assert!(listed(&wallet).await.contains(&other.to_string()));
    assert!(spendable(&wallet)
        .await
        .iter()
        .all(|coin| coin.txid != child.to_string()));

    // The other payment confirms: neither dropped transaction can confirm unless that
    // block is reorganised away. They are kept, unlisted, until it is six deep.
    chain.confirm(other);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        rows_sorted(&wallet),
        "confirmed:send:1,conflicted:cpfp:1,conflicted:send:1"
    );
    assert!(pending(&wallet).await.is_empty());
    for _ in 0..5 {
        chain.mine();
    }
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "");
}

#[tokio::test]
async fn a_dropped_payment_whose_coin_a_prepared_send_holds_is_not_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, dropped) = with_a_dropped_send(dir.path(), &chain, &[100_000]).await;
    let holder = at_the_rate_named(rate(1), |rate| {
        wallet
            .clone()
            .prepare_send_all_to_address(recipient(), rate, None)
    })
    .await
    .unwrap();
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(dropped.compute_txid().to_string(), rate(10))
            .await,
        Err(OnchainWalletError::UtxoNotSpendable)
    );
    drop(holder);
}

#[tokio::test]
async fn a_fee_bump_prepared_before_its_original_was_dropped_is_not_broadcast() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let sent = accepted(&send(&wallet, recipient(), 40_000).await);
    let bump = wallet
        .clone()
        .prepare_bump_fee_by_rbf(sent.to_string(), rate(10))
        .await
        .unwrap();
    chain.drop_tx(sent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    // The coins were free in between: the bump holds none of them.
    assert_eq!(
        bump.clone().broadcast().await,
        Err(OnchainWalletError::InputsAlreadySpent)
    );
    assert_eq!(chain.broadcast_count(), 1);
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
}

// ── Settling ────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_sync_that_finds_a_lost_fee_bump_settles_what_it_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let sent = accepted(&send(&wallet, recipient(), 40_000).await);
    chain.plan_broadcasts(&[FakeBroadcast::AcceptAndLoseReply]);
    let bump = wallet
        .clone()
        .bump_fee_by_rbf(sent.to_string(), rate(10))
        .await
        .unwrap();
    assert!(matches!(bump, OnchainSendResult::Unknown { .. }));
    assert_eq!(stored_rows(&wallet), "accepted:send:1,unknown:rbf:1");
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:rbf:1");
}

#[tokio::test]
async fn a_confirmed_broadcast_that_a_reorg_takes_out_is_tracked_again() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let before = balance(&wallet).await;
    let sent = accepted(&send(&wallet, recipient(), 40_000).await);
    let height = chain.confirm(sent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "confirmed:send:1");
    assert!(pending(&wallet).await.is_empty());
    // Not a pending broadcast for the calls either.
    assert_eq!(
        wallet
            .clone()
            .dismiss_dropped_broadcast(sent.to_string())
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    wallet.clone().stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    wallet.set_eviction_grace_for_test(0);
    assert_eq!(stored_rows(&wallet), "confirmed:send:1");

    // Another chain wins, without the transaction, which is back in the mempool.
    chain.reorg_from(height);
    chain.mine();
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    assert_eq!(
        pending(&wallet).await[0].state,
        OnchainBroadcastState::Accepted
    );

    // And then the mempool loses it.
    chain.drop_tx(sent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    assert_eq!(
        pending(&wallet).await[0].state,
        OnchainBroadcastState::Dropped
    );
    assert_eq!(balance(&wallet).await.total_sats, before.total_sats);
}

// ── Prepared sends ──────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn freeing_a_prepared_send_does_not_wait_for_the_wallet() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), 40_000, rate(1), None)
        .await
        .unwrap();
    assert!(spendable(&wallet).await.is_empty());

    let (freed_tx, freed_rx) = std::sync::mpsc::channel();
    let holder = Arc::clone(&wallet);
    tokio::task::spawn_blocking(move || {
        holder.with_state_locked_for_test(|| {
            // Freed on another thread, as an app's runtime does, while a call holds the
            // wallet.
            let freeing = std::thread::spawn(move || {
                drop(prepared);
                freed_tx.send(()).unwrap();
            });
            freed_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the drop waited for the state lock");
            freeing.join().unwrap();
        });
    })
    .await
    .unwrap();
    // The coin is free for reads at once, and the send is forgotten by the next call.
    assert_eq!(spendable(&wallet).await.len(), 1);
    assert_eq!(wallet.held_for_test(), (0, 0));
    accepted(&send(&wallet, recipient(), 40_000).await);
}

#[tokio::test]
async fn a_panic_in_a_broadcast_does_not_leave_the_send_broadcasting() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), 40_000, rate(1), None)
        .await
        .unwrap();
    wallet.panic_in_next_dispatch_for_test();
    assert!(matches!(
        prepared.clone().broadcast().await,
        Err(OnchainWalletError::Internal { .. })
    ));
    // Nothing was sent, the send is over, and its coin is free.
    assert_eq!(chain.broadcast_count(), 0);
    assert_eq!(
        prepared.clone().broadcast().await,
        Err(OnchainWalletError::PreparedSendCancelled)
    );
    assert_eq!(prepared.clone().cancel().await, Ok(()));
    assert_eq!(wallet.held_for_test(), (0, 0));
    assert_eq!(stored_rows(&wallet), "");
    accepted(&send(&wallet, recipient(), 40_000).await);
}

/// How long a sync's settling takes with many tracked transactions in a large wallet.
/// Run in release: `cargo test --release --lib settling_many -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "a measurement, run in release"]
async fn settling_many_broadcasts_in_a_large_wallet_is_quick() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    for n in 0..1_950u64 {
        chain.receive_confirmed(&address, 10_000 + n);
    }
    wallet.clone().sync().await.unwrap();
    for n in 0..50u8 {
        let coin = spendable(&wallet).await[0].clone();
        accepted(
            &wallet
                .clone()
                .send_to_address(
                    address_of(n + 1),
                    5_000,
                    rate(1),
                    Some(vec![outpoint(&coin)]),
                )
                .await
                .unwrap(),
        );
    }
    assert_eq!(pending(&wallet).await.len(), 50);
    let started = std::time::Instant::now();
    let rounds = 20;
    for _ in 0..rounds {
        wallet.settle_for_test();
    }
    let per_round = started.elapsed() / rounds;
    use std::io::Write;
    writeln!(
        std::io::stderr(),
        "settling 50 rows among 2,000 transactions: {per_round:?}"
    )
    .unwrap();
    assert!(per_round < Duration::from_millis(100), "{per_round:?}");
}

// ── Review round 3 ──────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_send_whose_fee_bump_went_out_is_never_reported_as_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let (started, release) = pause_next_broadcast(&chain);
    let sending = tokio::spawn(
        wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), None),
    );
    wait_for(started).await;
    let original = chain.last_broadcast().compute_txid();
    // The app bumps the send while its own answer is awaited, and the bump is taken.
    let bump = accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(5))
            .await
            .unwrap(),
    );
    chain.plan_broadcasts(&[FakeBroadcast::Reject(Rejection::FeeTooLow)]);
    release.send(()).unwrap();
    // "Rejected" would say the coins are free and the payment is not on its way. The
    // bump spends them and carries the payment.
    let result = sending.await.unwrap().unwrap();
    let original_tx = chain.broadcasts.lock().unwrap()[0].clone();
    assert_eq!(
        result,
        OnchainSendResult::Unknown {
            txid: original.to_string(),
            fee_sats: fee_of(&chain, &original_tx),
        }
    );
    assert!(chain.has_tx(bump));
    assert!(listed(&wallet).await.contains(&bump.to_string()));
    assert!(spendable(&wallet)
        .await
        .iter()
        .all(|coin| coin.txid == bump.to_string()));
    // The replaced one is no entry of its own once a sync has looked.
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:rbf:1");
    assert_eq!(pending(&wallet).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_send_whose_fee_bump_has_no_outcome_is_not_reported_as_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let (started, release) = pause_next_broadcast(&chain);
    let sending = tokio::spawn(
        wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), None),
    );
    wait_for(started).await;
    let original = chain.last_broadcast().compute_txid();
    // The bump's answer is lost: it may be in the network.
    chain.plan_broadcasts(&[FakeBroadcast::AcceptAndLoseReply]);
    let bump = txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(5))
            .await
            .unwrap(),
    );
    chain.plan_broadcasts(&[FakeBroadcast::Reject(Rejection::FeeTooLow)]);
    release.send(()).unwrap();
    let result = sending.await.unwrap().unwrap();
    assert!(
        matches!(result, OnchainSendResult::Unknown { .. }),
        "{result:?}"
    );
    // Both rows stay until a sync has looked: the coins are not free.
    assert_eq!(rows_sorted(&wallet), "unknown:rbf:1,unknown:send:1");
    assert!(spendable(&wallet)
        .await
        .iter()
        .all(|coin| coin.txid == bump.to_string()));
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:rbf:1");
    assert!(listed(&wallet).await.contains(&bump.to_string()));
}

#[tokio::test]
async fn a_lost_fee_bump_is_not_sent_again_over_a_payment_made_from_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let original = accepted(&send(&wallet, recipient(), 40_000).await);
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let bump = txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(5))
            .await
            .unwrap(),
    );
    wallet.clone().sync().await.unwrap();
    // The server lists the original: the lost bump left the list.
    assert_eq!(rows_sorted(&wallet), "accepted:send:1");
    // A payment to someone else from the original's change.
    let payment = accepted(&send(&wallet, address_of(9), 20_000).await);

    // Sending the bump again would replace the original, and the payment with it.
    let descendant = OnchainWalletError::TransactionHasDescendant {
        descendant_txid: payment.to_string(),
    };
    assert_eq!(
        wallet
            .clone()
            .rebroadcast_transaction(bump.to_string())
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(9))
            .await,
        Err(descendant)
    );
    assert_eq!(chain.broadcast_count(), 3);
    assert!(chain.has_tx(original) && chain.has_tx(payment));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_prepared_send_freed_during_another_build_fails_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[60_000; 6]).await;
    let mut tasks = Vec::new();
    for task in 0..2u8 {
        let wallet = wallet.clone();
        tasks.push(tokio::spawn(async move {
            for _ in 0..400 {
                match wallet
                    .clone()
                    .prepare_send_all_to_address(address_of(task + 1), rate(2), None)
                    .await
                {
                    // Freed, not cancelled: what Swift does when the review screen closes
                    // and Kotlin whenever its collector runs.
                    Ok(prepared) => drop(prepared),
                    Err(
                        OnchainWalletError::InsufficientFunds
                        | OnchainWalletError::NoSpendableOutputs,
                    ) => {}
                    Err(error) => panic!("{error:?}"),
                }
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(wallet.held_for_test(), (0, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_payment_dropped_behind_a_refused_child_is_dropped_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let payment = accepted(&send(&wallet, recipient(), 40_000).await);
    let payment_tx = chain.last_broadcast();
    let change: Vec<OnchainOutPoint> = spendable(&wallet)
        .await
        .iter()
        .filter(|coin| coin.txid == payment.to_string())
        .map(outpoint)
        .collect();
    let other: Vec<OnchainOutPoint> = spendable(&wallet)
        .await
        .iter()
        .filter(|coin| coin.txid != payment.to_string())
        .map(outpoint)
        .collect();
    assert_eq!((change.len(), other.len()), (1, 1));

    // The server loses the payment while a child of it is on its way: the child keeps it
    // counted through the sync.
    chain.drop_tx(payment);
    let (started, release) = pause_next_broadcast(&chain);
    let child = tokio::spawn(wallet.clone().send_to_address(
        address_of(5),
        10_000,
        rate(1),
        Some(change),
    ));
    wait_for(started).await;
    wallet.clone().sync().await.unwrap();
    assert!(listed(&wallet).await.contains(&payment.to_string()));
    release.send(()).unwrap();
    assert!(matches!(
        child.await.unwrap().unwrap(),
        OnchainSendResult::Rejected { .. }
    ));

    // The child is taken back, and the payment went with it. Its row says so in the same
    // write, so the rule for its address holds before the next sync.
    assert!(!listed(&wallet).await.contains(&payment.to_string()));
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    assert_eq!(
        pending(&wallet).await[0].state,
        OnchainBroadcastState::Dropped
    );
    assert_eq!(
        wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), Some(other))
            .await,
        Err(dropped_error(&payment_tx))
    );
    let (_copy, stored) = open_copy_of(dir.path(), &chain);
    assert_eq!(stored_rows(&stored), "dropped:send:1");
}

#[tokio::test]
async fn a_broadcast_that_lost_to_a_conflict_is_kept_until_the_conflict_is_deep() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let coin = spendable(&wallet).await[0].clone();
    let coin = OutPoint::new(coin.txid.parse().unwrap(), coin.vout);
    let sent = accepted(&send(&wallet, recipient(), 40_000).await);
    let sent_tx = chain.last_broadcast();

    // Another device on the same seed spends the coin, and that one confirms.
    chain.drop_tx(sent);
    let rival = chain.spend(coin, &[(&address_of(8), 99_000)]);
    let height = chain.confirm(rival);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "conflicted:send:1");
    // Not an entry the app lists: there is nothing to do about it.
    assert!(pending(&wallet).await.is_empty());
    for _ in 0..3 {
        chain.mine();
    }
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "conflicted:send:1");

    // A reorg takes the rival out, and it does not come back. The payment is tracked,
    // and can be sent again.
    chain.reorg_from(height);
    chain.drop_tx(rival);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    assert_eq!(pending(&wallet).await.len(), 1);
    resent(
        &wallet
            .clone()
            .rebroadcast_transaction(sent.to_string())
            .await
            .unwrap(),
    );
    assert!(chain.has_tx(sent));

    // Six deep, the row of a transaction that lost is gone.
    chain.drop_tx(sent);
    let rival = chain.spend(coin, &[(&address_of(8), 98_000)]);
    chain.confirm(rival);
    for _ in 0..4 {
        chain.mine();
    }
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "conflicted:send:2");
    chain.mine();
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "");
    assert_eq!(retired_rows(&wallet), 0);
    drop(sent_tx);
}

#[tokio::test]
async fn a_last_attempt_in_the_future_counts_as_now() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let sent = txid(&send(&wallet, recipient(), 40_000).await);
    // The device's clock was a year ahead when it was sent, and is right again.
    wallet
        .store_for_test()
        .execute_for_test("UPDATE broadcasts SET last_attempt_at = last_attempt_at + 31536000");
    wallet.clone().stop().await.unwrap();
    drop(wallet);
    let wallet = open(dir.path(), &chain);
    wallet.set_eviction_grace_for_test(4);
    wallet.set_unknown_dismiss_age_for_test(1);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    // The attempt counts as made when the wallet opened: the wait starts over, and ends.
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "unknown:send:1");
    let stored: u64 = wallet
        .store_for_test()
        .query_for_test("SELECT MAX(last_attempt_at) FROM broadcasts")
        .parse()
        .unwrap();
    assert!(stored <= now + 2, "{stored} is after {now}");
    tokio::time::sleep(Duration::from_millis(4_200)).await;
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    wallet
        .clone()
        .dismiss_dropped_broadcast(sent.to_string())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_send_with_no_outcome_and_a_clock_that_was_ahead_can_be_dismissed_in_time() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    chain.lookup_cannot_tell.store(true, Ordering::SeqCst);
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let sent = txid(&send(&wallet, recipient(), 40_000).await);
    wallet
        .store_for_test()
        .execute_for_test("UPDATE broadcasts SET last_attempt_at = last_attempt_at + 31536000");
    wallet.clone().stop().await.unwrap();
    drop(wallet);
    let wallet = open(dir.path(), &chain);
    wallet.set_unknown_dismiss_age_for_test(1);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "unknown:send:1");
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    wallet
        .clone()
        .dismiss_dropped_broadcast(sent.to_string())
        .await
        .unwrap();
    assert!(pending(&wallet).await.is_empty());
}

#[tokio::test]
async fn one_sync_against_an_empty_mempool_drops_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    let one = accepted(&send(&wallet, recipient(), 40_000).await);
    let one_tx = chain.last_broadcast();
    let two = accepted(&send(&wallet, address_of(4), 40_000).await);
    let before = balance(&wallet).await;

    // The server was restarted: its mempool is empty for a moment.
    chain.drop_tx(one);
    chain.drop_tx(two);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send:1,accepted:send:1");
    assert_eq!(balance(&wallet).await, before);
    assert!(listed(&wallet).await.contains(&one.to_string()));
    // One of them is back at the next sync, and stays. The other is missed a second
    // time, a minute after the first, and dropped: its coins are free.
    chain.add_tx(one_tx);
    wallet.age_misses_for_test(60);
    wallet.clone().sync().await.unwrap();
    assert_eq!(rows_sorted(&wallet), "accepted:send:1,dropped:send:1");
    assert!(listed(&wallet).await.contains(&one.to_string()));
    assert!(!listed(&wallet).await.contains(&two.to_string()));

    // A miss, a sync that finds it, and a miss are not two misses.
    chain.drop_tx(one);
    wallet.clone().sync().await.unwrap();
    let one_tx = chain.broadcasts.lock().unwrap()[0].clone();
    chain.add_tx(one_tx);
    wallet.age_misses_for_test(60);
    wallet.clone().sync().await.unwrap();
    chain.drop_tx(one);
    wallet.clone().sync().await.unwrap();
    assert!(listed(&wallet).await.contains(&one.to_string()));
    wallet.age_misses_for_test(60);
    wallet.clone().sync().await.unwrap();
    assert_eq!(rows_sorted(&wallet), "dropped:send:1,dropped:send:1");
    assert_eq!(spendable(&wallet).await.len(), 2);
    assert_eq!(balance(&wallet).await.total_sats, 200_000);
}

#[tokio::test]
async fn a_send_that_never_arrived_is_dropped_by_the_second_sync_that_misses_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let sent = txid(&send(&wallet, recipient(), 40_000).await);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "unknown:send:1");
    // Its coin is still spent, as far as the wallet counts.
    assert!(spendable(&wallet)
        .await
        .iter()
        .all(|coin| coin.txid == sent.to_string()));
    wallet.age_misses_for_test(60);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    assert!(spendable(&wallet)
        .await
        .iter()
        .all(|coin| coin.txid != sent.to_string()));
    assert_eq!(spendable(&wallet).await.len(), 1);
    // The grace period still comes first: an attempt just made is not counted as missed.
    wallet.set_eviction_grace_for_test(3_600);
    resent(
        &wallet
            .clone()
            .rebroadcast_transaction(sent.to_string())
            .await
            .unwrap(),
    );
    chain.drop_tx(sent);
    for _ in 0..3 {
        wallet.clone().sync().await.unwrap();
    }
    assert_eq!(stored_rows(&wallet), "accepted:send:2");
}

#[tokio::test]
async fn a_stop_after_a_panic_under_the_lock_writes_nothing_staged() {
    for panics in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = open(dir.path(), &chain);
        wallet.clone().new_address().await.unwrap();
        // A change that could not be written stays staged for the next write.
        let store = wallet.store_for_test();
        store.fail_writes(true);
        assert!(matches!(
            wallet.clone().new_address().await,
            Err(OnchainWalletError::Persistence { .. })
        ));
        store.fail_writes(false);
        drop(store);
        if panics {
            assert!(matches!(
                wallet.clone().panic_under_lock_for_test().await,
                Err(OnchainWalletError::Internal { .. })
            ));
        }
        wallet.stop().await.unwrap();
        let wallet = open(dir.path(), &chain);
        // After a panic the wallets may be half changed, and what they staged is not
        // written: the store has what the last whole write left.
        let next = wallet.clone().new_address_info().await.unwrap().index;
        assert_eq!(next, if panics { 1 } else { 2 }, "panic: {panics}");
    }
}

#[tokio::test]
async fn a_bump_that_could_not_be_stored_leaves_the_replaced_one_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let original = accepted(&send(&wallet, recipient(), 40_000).await);
    let first = accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(4))
            .await
            .unwrap(),
    );
    assert_eq!(retired_rows(&wallet), 1);
    let before = (pending(&wallet).await, balance(&wallet).await);

    // The second bump's row cannot be written: nothing is sent, and the rows in memory
    // are what the store has, the retired one included.
    let store = wallet.store_for_test();
    store.fail_writes(true);
    assert!(matches!(
        wallet
            .clone()
            .bump_fee_by_rbf(first.to_string(), rate(9))
            .await,
        Err(OnchainWalletError::Persistence { .. })
    ));
    store.fail_writes(false);
    assert_eq!(chain.broadcast_count(), 2);
    assert_eq!((pending(&wallet).await, balance(&wallet).await), before);
    assert_eq!(wallet.held_for_test(), (0, 0));
    wallet.clone().new_address().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:rbf:1");
    assert_eq!(retired_rows(&wallet), 1);

    // The payment is still guarded by every version: the server loses the bump, and a new
    // send to the address spends their coin.
    chain.drop_tx(first);
    wallet.clone().sync().await.unwrap();
    let again = accepted(&send(&wallet, recipient(), 20_000).await);
    let first_tx = chain.broadcasts.lock().unwrap()[0].clone();
    assert!(!inputs(&chain.tx(again).unwrap()).is_disjoint(&inputs(&first_tx)));
}

// ── Review round 4 ──────────────────────────────────────────────────────

#[tokio::test]
async fn a_dismissed_transaction_a_server_lists_again_is_tracked_and_stays_counted() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, tx) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;
    let sent = tx.compute_txid();
    wallet
        .clone()
        .dismiss_dropped_broadcast(sent.to_string())
        .await
        .unwrap();
    assert!(pending(&wallet).await.is_empty());
    assert_eq!(balance(&wallet).await.total_sats, 200_000);

    // Another node still had it and relays it back: the wallet counts it, and tracks it
    // again, so the app sees what holds the coin.
    assert!(chain.relay(&tx));
    wallet.clone().sync().await.unwrap();
    let synced = balance(&wallet).await;
    assert!(synced.total_sats < 200_000);
    assert!(listed(&wallet).await.contains(&sent.to_string()));
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    assert_eq!(retired_rows(&wallet), 0);

    // Opening the wallet changes nothing of that, before a sync and after it.
    for _ in 0..2 {
        wallet.clone().stop().await.unwrap();
        let wallet = open(dir.path(), &chain);
        assert_eq!(balance(&wallet).await, synced);
        assert!(listed(&wallet).await.contains(&sent.to_string()));
        assert_eq!(stored_rows(&wallet), "accepted:send:1");
        // A send in that window finds the coin spent.
        assert_eq!(
            wallet
                .clone()
                .prepare_send_to_address(address_of(0x55), 190_000, rate(1), None)
                .await
                .err(),
            Some(OnchainWalletError::InsufficientFunds)
        );
        wallet.clone().sync().await.unwrap();
        assert_eq!(balance(&wallet).await, synced);
        wallet.clone().stop().await.unwrap();
    }
}

#[tokio::test]
async fn a_dismissed_transaction_that_confirms_is_the_payment_again() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, tx) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;
    let sent = tx.compute_txid();
    wallet
        .clone()
        .dismiss_dropped_broadcast(sent.to_string())
        .await
        .unwrap();
    assert!(chain.relay(&tx));
    let height = chain.confirm(sent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "confirmed:send:1");
    // A reorg that takes it out finds it tracked.
    chain.reorg_from(height);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    assert!(listed(&wallet).await.contains(&sent.to_string()));
}

#[tokio::test]
async fn two_syncs_right_after_each_other_do_not_drop_a_payment() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[1_000_000, 600_000]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(20), None)
            .await
            .unwrap(),
    );
    let tx = chain.last_broadcast();
    wallet.clone().sync().await.unwrap();
    let before = balance(&wallet).await;

    // The server was restarted and is still loading its mempool. The app syncs twice in
    // a moment, when it comes to the foreground and when the user pulls to refresh.
    chain.drop_tx(sent);
    for _ in 0..5 {
        wallet.clone().sync().await.unwrap();
        assert_eq!(stored_rows(&wallet), "accepted:send:1");
    }
    assert_eq!(balance(&wallet).await, before);
    // Its coin is not free for a payment to someone else, which would cancel it.
    let other = wallet
        .clone()
        .send_to_address(address_of(0x42), 500_000, rate(1), None)
        .await
        .unwrap();
    let other = accepted(&other);
    assert!(inputs(&chain.tx(other).unwrap()).is_disjoint(&inputs(&tx)));

    // The mempool is back: nothing happened.
    assert!(chain.relay(&tx));
    wallet.clone().sync().await.unwrap();
    wallet.clone().sync().await.unwrap();
    assert_eq!(rows_sorted(&wallet), "accepted:send:1,accepted:send:1");
    assert!(listed(&wallet).await.contains(&sent.to_string()));
}

#[tokio::test]
async fn a_second_miss_counts_after_a_minute_and_not_for_a_new_block() {
    {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded(dir.path(), &chain, &[1_000_000]).await;
        wallet.set_eviction_grace_for_test(0);
        wallet.set_misses_before_drop_for_test(2);
        let sent = accepted(&send(&wallet, recipient(), 40_000).await);
        wallet.clone().sync().await.unwrap();
        chain.drop_tx(sent);
        wallet.clone().sync().await.unwrap();
        wallet.clone().sync().await.unwrap();
        assert_eq!(stored_rows(&wallet), "accepted:send:1");

        // A new block without the transaction is not enough, and neither is less than
        // a minute.
        chain.mine();
        wallet.age_misses_for_test(50);
        wallet.clone().sync().await.unwrap();
        assert_eq!(stored_rows(&wallet), "accepted:send:1");
        wallet.age_misses_for_test(10);
        wallet.clone().sync().await.unwrap();
        assert_eq!(stored_rows(&wallet), "dropped:send:1");
        assert_eq!(balance(&wallet).await.total_sats, 1_000_000);

        // Sent again and lost again, it starts over: the old miss is forgotten.
        resent(
            &wallet
                .clone()
                .rebroadcast_transaction(sent.to_string())
                .await
                .unwrap(),
        );
        wallet.clone().sync().await.unwrap();
        assert_eq!(stored_rows(&wallet), "accepted:send:2");
        chain.drop_tx(sent);
        wallet.clone().sync().await.unwrap();
        assert_eq!(stored_rows(&wallet), "accepted:send:2");
    }
}

#[tokio::test]
async fn more_lost_payments_than_a_sync_asks_about_are_all_dropped() {
    for count in [25usize, 40, 60] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded(dir.path(), &chain, &vec![100_000u64; count]).await;
        wallet.set_eviction_grace_for_test(0);
        wallet.set_misses_before_drop_for_test(2);
        let mut sent = Vec::new();
        for coin in spendable(&wallet).await {
            let result = wallet
                .clone()
                .send_to_address(
                    address_of(0x31),
                    30_000,
                    rate(1),
                    Some(vec![outpoint(&coin)]),
                )
                .await
                .unwrap();
            sent.push(accepted(&result));
        }
        assert_eq!(sent.len(), count);
        wallet.clone().sync().await.unwrap();
        for txid in &sent {
            chain.drop_tx(*txid);
        }
        // A sync asks about twenty of them. A miss is kept while the syncs ask about the
        // others, so each is dropped the second time its turn comes.
        let dropped = |rows: Vec<OnchainPendingBroadcast>| {
            rows.iter()
                .filter(|row| row.state == OnchainBroadcastState::Dropped)
                .count()
        };
        let mut syncs = 0;
        while dropped(pending(&wallet).await) < count {
            wallet.clone().sync().await.unwrap();
            wallet.age_misses_for_test(60);
            syncs += 1;
            assert!(
                syncs <= 2 * count.div_ceil(20) + 1,
                "{count}: {syncs} syncs"
            );
        }
        assert_eq!(balance(&wallet).await.total_sats, 100_000 * count as u64);
    }
}

#[tokio::test]
async fn a_dismissal_whose_write_failed_did_not_happen() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, tx) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;
    let sent = tx.compute_txid();
    wallet.store_for_test().fail_commits(true);
    assert!(matches!(
        wallet
            .clone()
            .dismiss_dropped_broadcast(sent.to_string())
            .await,
        Err(OnchainWalletError::Persistence { .. })
    ));
    // The app was told it failed: the entry is still listed, still guards its address
    // and can still be sent again.
    let listed_rows = pending(&wallet).await;
    assert_eq!(listed_rows.len(), 1);
    assert_eq!(listed_rows[0].state, OnchainBroadcastState::Dropped);
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    wallet.store_for_test().fail_commits(false);
    let coin: Vec<OnchainOutPoint> = spendable(&wallet)
        .await
        .iter()
        .filter(|coin| !inputs(&tx).contains(&OutPoint::new(coin.txid.parse().unwrap(), coin.vout)))
        .map(outpoint)
        .collect();
    assert_eq!(
        wallet
            .clone()
            .send_to_address(recipient(), 20_000, rate(1), Some(coin))
            .await,
        Err(dropped_error(&tx))
    );
    // A restart finds the same.
    wallet.clone().stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    assert_eq!(pending(&wallet).await.len(), 1);
    // And the dismissal works when the store does.
    wallet
        .clone()
        .dismiss_dropped_broadcast(sent.to_string())
        .await
        .unwrap();
    assert!(pending(&wallet).await.is_empty());
    assert_eq!(stored_rows(&wallet), "");
}

// ── Misses ──────────────────────────────────────────────────────────────

fn state_in(rows: &[OnchainPendingBroadcast], txid: Txid) -> Option<OnchainBroadcastState> {
    rows.iter()
        .find(|row| row.txid == txid.to_string())
        .map(|row| row.state)
}

#[tokio::test]
async fn an_accepted_rebroadcast_forgets_the_miss_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 90_000]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let sent = txid(&send(&wallet, recipient(), 30_000).await);
    // It never arrived, and the first sync misses it.
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        state_in(&pending(&wallet).await, sent),
        Some(OnchainBroadcastState::Unknown)
    );
    // More than a minute later it is sent again, and the server takes it.
    wallet.age_misses_for_test(61);
    resent(
        &wallet
            .clone()
            .rebroadcast_transaction(sent.to_string())
            .await
            .unwrap(),
    );
    assert!(chain.has_tx(sent));

    // The server restarts with an empty mempool. One sync that sees that is one miss.
    chain.drop_tx(sent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        state_in(&pending(&wallet).await, sent),
        Some(OnchainBroadcastState::Accepted)
    );
    assert!(listed(&wallet).await.contains(&sent.to_string()));
    // And the second, a minute later, drops it as before.
    wallet.age_misses_for_test(60);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        state_in(&pending(&wallet).await, sent),
        Some(OnchainBroadcastState::Dropped)
    );
}

#[tokio::test]
async fn a_miss_at_one_server_does_not_count_at_another() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 90_000]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    let sent = accepted(&send(&wallet, recipient(), 30_000).await);
    chain.drop_tx(sent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        state_in(&pending(&wallet).await, sent),
        Some(OnchainBroadcastState::Accepted)
    );

    wallet
        .clone()
        .set_electrum_server("tcp://127.0.0.1:60002".into())
        .await
        .unwrap();
    wallet.age_misses_for_test(60);
    // The first sync at the new server is its first miss.
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        state_in(&pending(&wallet).await, sent),
        Some(OnchainBroadcastState::Accepted)
    );
    // Setting the same server again changes nothing: its miss stands.
    wallet
        .clone()
        .set_electrum_server("tcp://127.0.0.1:60002".into())
        .await
        .unwrap();
    wallet.age_misses_for_test(60);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        state_in(&pending(&wallet).await, sent),
        Some(OnchainBroadcastState::Dropped)
    );
}

#[tokio::test]
async fn a_miss_from_a_clock_that_was_set_back_counts_from_now() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    let sent = accepted(&send(&wallet, recipient(), 30_000).await);
    chain.drop_tx(sent);
    wallet.clone().sync().await.unwrap();
    // The clock goes back an hour: the miss is from a time that has not come yet.
    wallet.postdate_misses_for_test(3_600);
    // The sync that sees that is no second miss, and counts the first from now.
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        state_in(&pending(&wallet).await, sent),
        Some(OnchainBroadcastState::Accepted)
    );
    // A minute later, not an hour and a minute, the next one drops it.
    wallet.age_misses_for_test(60);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        state_in(&pending(&wallet).await, sent),
        Some(OnchainBroadcastState::Dropped)
    );
}

#[tokio::test]
async fn a_child_is_refused_for_a_dropped_parent_only_while_the_parent_can_be_sent_again() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let parent = accepted(&send(&wallet, recipient(), 30_000).await);
    // Paid from the parent's change.
    let child = accepted(&send(&wallet, address_of(0x61), 20_000).await);
    chain.drop_tx(parent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(rows_sorted(&wallet), "dropped:send:1,dropped:send:1");

    // While the parent is a dropped entry, the advice is to send it again first.
    assert_eq!(
        wallet
            .clone()
            .rebroadcast_transaction(child.to_string())
            .await,
        Err(OnchainWalletError::ParentTransactionDropped {
            parent_txid: parent.to_string()
        })
    );
    // Dismissed, it cannot be sent again, so the error does not name it.
    wallet
        .clone()
        .dismiss_dropped_broadcast(parent.to_string())
        .await
        .unwrap();
    assert_eq!(
        wallet
            .clone()
            .rebroadcast_transaction(parent.to_string())
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    for result in [
        wallet
            .clone()
            .rebroadcast_transaction(child.to_string())
            .await
            .map(|_| ()),
        wallet
            .clone()
            .bump_fee_by_rbf(child.to_string(), rate(20))
            .await
            .map(|_| ()),
    ] {
        assert_eq!(result, Err(OnchainWalletError::InputsAlreadySpent));
    }
    // What is left for the child is to dismiss it.
    wallet
        .clone()
        .dismiss_dropped_broadcast(child.to_string())
        .await
        .unwrap();
    assert!(pending(&wallet).await.is_empty());
}

#[tokio::test]
async fn a_dropped_bump_over_two_accounts_does_not_bring_its_original_back() {
    // The original goes out of an account only while that account counts it, and the
    // order the transactions are taken out in goes by their ids: with these amounts
    // some are taken out before what stands in front of them in the other account.
    for amount in [70_000, 71_000, 72_000, 73_000, 74_000, 75_000] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = open(dir.path(), &chain);
        wallet.set_change_place_for_test(0);
        wallet
            .clone()
            .add_address_type_to_monitor(OnchainAddressType::Taproot)
            .await
            .unwrap();
        fund_type(&wallet, &chain, OnchainAddressType::NativeSegwit, 60_000).await;
        fund_type(&wallet, &chain, OnchainAddressType::Taproot, 50_000).await;
        wallet.clone().sync().await.unwrap();
        wallet.set_eviction_grace_for_test(0);
        // A payment from a coin of each account and a fee bump of it. Then a child of
        // the bump, which only the account with the change knows, and a bump of the
        // child. The server takes them all.
        let coins: Vec<OnchainOutPoint> = spendable(&wallet).await.iter().map(outpoint).collect();
        assert_eq!(coins.len(), 2);
        let original = accepted(
            &wallet
                .clone()
                .send_to_address(recipient(), amount, rate(1), Some(coins))
                .await
                .unwrap(),
        );
        let bump = accepted(
            &wallet
                .clone()
                .bump_fee_by_rbf(original.to_string(), rate(3))
                .await
                .unwrap(),
        );
        let child = accepted(
            &wallet
                .clone()
                .accelerate_by_cpfp(bump.to_string(), Some(rate(6)), None)
                .await
                .unwrap(),
        );
        let child_bump = accepted(
            &wallet
                .clone()
                .bump_fee_by_rbf(child.to_string(), rate(12))
                .await
                .unwrap(),
        );
        assert_eq!(rows_sorted(&wallet), "accepted:rbf:1,accepted:rbf:1");

        // The server loses them. The account without the child takes the bump out and
        // counts the original again; the other one falls back to the first child, which
        // keeps the bump in. No server has any of them, so all go in the same sync.
        chain.drop_tx(bump);
        assert!(!chain.has_tx(child_bump));
        wallet.clone().sync().await.unwrap();
        assert_eq!(
            rows_sorted(&wallet),
            "dropped:rbf:1,dropped:rbf:1",
            "{amount}"
        );
        let now = listed(&wallet).await;
        for gone in [original, bump, child, child_bump] {
            assert!(!now.contains(&gone.to_string()), "{amount}");
        }
        assert_eq!(balance(&wallet).await.spendable_sats, 110_000, "{amount}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_send_behind_another_transaction_does_not_come_back_with_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    // A payment the server has, and a fee bump of it that never arrives. The wallet
    // counts the bump.
    let original = accepted(&send(&wallet, recipient(), 30_000).await);
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let bump = txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(5))
            .await
            .unwrap(),
    );
    let bump_tx = chain.last_broadcast();
    // A send from the bump's change is on its way when a sync finds the server without
    // the bump: the original counts again, and the send stands behind it.
    let (started, release) = pause_next_broadcast(&chain);
    let sending = tokio::spawn(wallet.clone().send_to_address(
        address_of(0x61),
        20_000,
        rate(2),
        None,
    ));
    wait_for(started).await;
    wallet.clone().sync().await.unwrap();
    assert!(listed(&wallet).await.contains(&original.to_string()));
    // The server refuses the send: its parent is not there.
    chain.plan_broadcasts(&[FakeBroadcast::Reject(Rejection::MissingInputs)]);
    release.send(()).unwrap();
    let refused = sending.await.unwrap().unwrap();
    assert!(
        matches!(refused, OnchainSendResult::Rejected { .. }),
        "{refused:?}"
    );
    let refused = txid(&refused);
    // The lost bump left the list with the original listed.
    assert_eq!(rows_sorted(&wallet), "accepted:send:1");

    // A server lists the bump after all. The refused send has no entry and no server
    // has it: it does not come back with the bump.
    assert!(chain.relay(&bump_tx));
    wallet.clone().sync().await.unwrap();
    let now = listed(&wallet).await;
    assert!(now.contains(&bump.to_string()));
    assert!(!now.contains(&refused.to_string()));
    wallet.clone().sync().await.unwrap();
    assert!(!listed(&wallet).await.contains(&refused.to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_bump_of_a_confirmed_payment_does_not_come_back_after_a_reorg() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let original = accepted(&send(&wallet, recipient(), 30_000).await);
    // A fee bump is on its way when a block confirms the original, and a sync sees it.
    let (started, release) = pause_next_broadcast(&chain);
    let bumping = tokio::spawn(
        wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(5)),
    );
    wait_for(started).await;
    let height = chain.confirm(original);
    wallet.clone().sync().await.unwrap();
    chain.plan_broadcasts(&[FakeBroadcast::Reject(Rejection::MissingInputs)]);
    release.send(()).unwrap();
    let refused = bumping.await.unwrap().unwrap();
    assert!(
        matches!(refused, OnchainSendResult::Rejected { .. }),
        "{refused:?}"
    );
    let refused = txid(&refused);

    // The block is reorganised away and no server has the original any more. The
    // refused bump has no entry: it does not take the original's place.
    chain.reorg_from(height);
    chain.drop_tx(original);
    wallet.clone().sync().await.unwrap();
    let now = listed(&wallet).await;
    assert!(!now.contains(&refused.to_string()), "{now:?}");
    wallet.clone().sync().await.unwrap();
    let now = listed(&wallet).await;
    assert!(!now.contains(&refused.to_string()), "{now:?}");
    assert!(!now.contains(&original.to_string()), "{now:?}");
    assert_eq!(balance(&wallet).await.spendable_sats, 100_000);
}

/// As the app does it: open, sync a few times within a minute, close.
async fn short_session(dir: &std::path::Path, chain: &Arc<FakeChain>) -> String {
    let wallet = open(dir, chain);
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    wallet.clone().sync().await.unwrap();
    wallet.clone().sync().await.unwrap();
    let rows = stored_rows(&wallet);
    wallet.age_misses_for_test(50);
    wallet.clone().stop().await.unwrap();
    rows
}

#[tokio::test]
async fn a_lost_send_is_dropped_by_an_app_that_is_never_open_for_a_minute() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    let sent = accepted(&send(&wallet, recipient(), 40_000).await);
    chain.drop_tx(sent);
    wallet.clone().stop().await.unwrap();
    drop(wallet);

    // The first session misses it, and the miss is stored with its time.
    assert_eq!(short_session(dir.path(), &chain).await, "accepted:send:1");
    // The next one comes 50 seconds after that miss: still too early.
    assert_eq!(short_session(dir.path(), &chain).await, "accepted:send:1");
    // And the one after it is the second miss, more than a minute after the first.
    assert_eq!(short_session(dir.path(), &chain).await, "dropped:send:1");
}

#[tokio::test]
async fn a_stored_miss_is_forgotten_with_the_server_it_came_from() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    let sent = accepted(&send(&wallet, recipient(), 40_000).await);
    chain.drop_tx(sent);
    wallet.clone().sync().await.unwrap();
    let missed = |wallet: &OnchainWallet| {
        wallet
            .store_for_test()
            .query_for_test("SELECT count(*) FROM broadcasts WHERE missed_at IS NOT NULL")
    };
    assert_eq!(missed(&wallet), "1");
    wallet
        .clone()
        .set_electrum_server("tcp://127.0.0.1:60002".into())
        .await
        .unwrap();
    assert_eq!(missed(&wallet), "0");

    // Opened again more than a minute later, the first sync is the first miss.
    wallet.clone().stop().await.unwrap();
    drop(wallet);
    let wallet = open(dir.path(), &chain);
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    assert_eq!(missed(&wallet), "1");
    // A server that has the transaction again forgets the miss in the store too.
    assert!(chain.relay(&chain.last_broadcast()));
    wallet.clone().sync().await.unwrap();
    assert_eq!(missed(&wallet), "0");
}

#[tokio::test]
async fn a_missed_payment_sent_again_without_an_answer_is_not_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 90_000, 80_000]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    let sent = accepted(&send(&wallet, recipient(), 30_000).await);
    let tx = chain.last_broadcast();
    let state = |rows: &[OnchainPendingBroadcast]| state_in(rows, sent);

    // The server loses it, a sync misses it, and the next broadcast never arrives.
    chain.drop_tx(sent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        state(&pending(&wallet).await),
        Some(OnchainBroadcastState::Accepted)
    );
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    wallet
        .clone()
        .rebroadcast_transaction(sent.to_string())
        .await
        .unwrap();
    assert_eq!(
        state(&pending(&wallet).await),
        Some(OnchainBroadcastState::Unknown)
    );
    // No server is known to have it, so a payment to the same address does not go out
    // beside it.
    let beside = wallet
        .clone()
        .send_to_address(recipient(), 20_000, rate(2), None)
        .await;
    assert!(
        matches!(
            beside,
            Err(OnchainWalletError::UnsettledBroadcastPaysAddress { .. })
        ),
        "{beside:?}"
    );

    assert!(chain.relay(&tx));
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        state(&pending(&wallet).await),
        Some(OnchainBroadcastState::Accepted)
    );
}

#[tokio::test]
async fn a_rebroadcast_whose_answer_is_lost_forgets_the_miss_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 90_000]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let sent = txid(&send(&wallet, recipient(), 30_000).await);
    let tx = chain.last_broadcast();
    // It never arrived, and the first sync misses it.
    wallet.clone().sync().await.unwrap();
    // More than a minute later it is sent again. It arrives, and the answer is lost.
    wallet.age_misses_for_test(120);
    chain.plan_broadcasts(&[FakeBroadcast::AcceptAndLoseReply]);
    wallet
        .clone()
        .rebroadcast_transaction(sent.to_string())
        .await
        .unwrap();
    assert!(chain.has_tx(sent));

    // The server restarts with an empty mempool. One sync that sees that is one miss.
    chain.drop_tx(sent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        state_in(&pending(&wallet).await, sent),
        Some(OnchainBroadcastState::Unknown)
    );
    assert!(listed(&wallet).await.contains(&sent.to_string()));
    // The mempool is back: the payment was never free to be made again.
    assert!(chain.relay(&tx));
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        state_in(&pending(&wallet).await, sent),
        Some(OnchainBroadcastState::Accepted)
    );
}
