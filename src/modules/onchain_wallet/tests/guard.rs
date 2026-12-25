//! A payment is not paid twice: the cases of the rule that a new send to an address shares
//! a coin with every transaction of a payment to it that may still confirm.
//! `payments.rs` checks the same rule on random histories.

use std::collections::HashSet;
use std::sync::Arc;

use bitcoin::{OutPoint, Transaction, Txid};

use super::super::errors::OnchainWalletError;
use super::super::types::*;
use super::super::wallet::OnchainWallet;
use super::send::*;
use super::support::*;

use OnchainBroadcastRejection as Rejection;

fn shares_a_coin(a: &Transaction, b: &Transaction) -> bool {
    !inputs(a).is_disjoint(&inputs(b))
}

async fn pay(
    wallet: &Arc<OnchainWallet>,
    sats: u64,
) -> Result<OnchainSendResult, OnchainWalletError> {
    at_the_rate_named(rate(1), |rate| {
        wallet
            .clone()
            .send_to_address(recipient(), sats, rate, None)
    })
    .await
}

fn named(coins: &[OutPoint]) -> Option<Vec<OnchainOutPoint>> {
    Some(
        coins
            .iter()
            .map(|coin| OnchainOutPoint {
                txid: coin.txid.to_string(),
                vout: coin.vout,
            })
            .collect(),
    )
}

fn unsettled(txid: Txid) -> OnchainWalletError {
    OnchainWalletError::UnsettledBroadcastPaysAddress {
        txid: txid.to_string(),
    }
}

fn dropped(txid: Txid) -> OnchainWalletError {
    OnchainWalletError::DroppedBroadcastPaysAddress {
        txid: txid.to_string(),
    }
}

// ── A follow-up counts once its outcome is settled ──────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follow_up_whose_answer_is_awaited_does_not_free_the_address() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, lost) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;

    let (started, release) = pause_next_broadcast(&chain);
    let first = tokio::spawn(
        wallet
            .clone()
            .send_to_address(recipient(), 30_000, rate(10), None),
    );
    wait_for(started).await;
    let first_tx = chain.last_broadcast();
    let first_txid = first_tx.compute_txid();
    assert!(shares_a_coin(&first_tx, &lost));

    // While the server's answer is awaited, the follow-up proves nothing: another send to
    // the address, automatic, prepared or of everything, waits for it.
    assert_eq!(pay(&wallet, 20_000).await, Err(unsettled(first_txid)));
    assert_eq!(
        wallet
            .clone()
            .prepare_send_to_address(recipient(), 20_000, rate(1), None)
            .await
            .err(),
        Some(unsettled(first_txid))
    );
    assert_eq!(
        wallet
            .clone()
            .send_all_to_address(recipient(), rate(1), None)
            .await,
        Err(unsettled(first_txid))
    );
    assert_eq!(
        wallet
            .clone()
            .calculate_total_fee(recipient(), 20_000, rate(1), None)
            .await,
        Err(unsettled(first_txid))
    );
    // Another address is paid as ever.
    accepted(
        &wallet
            .clone()
            .send_to_address(address_of(7), 20_000, rate(1), None)
            .await
            .unwrap(),
    );
    assert_eq!(chain.broadcast_count(), 3);

    // The follow-up is refused and taken back. The dropped payment is what it was.
    chain.plan_broadcasts(&[FakeBroadcast::Reject(Rejection::FeeTooLow)]);
    release.send(()).unwrap();
    assert!(matches!(
        first.await.unwrap().unwrap(),
        OnchainSendResult::Rejected { .. }
    ));
    let again = accepted(&pay(&wallet, 20_000).await.unwrap());
    assert!(shares_a_coin(&chain.tx(again).unwrap(), &lost));
}

#[tokio::test]
async fn a_follow_up_with_no_known_outcome_does_not_free_the_address() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, lost) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;

    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let follow_up = txid(&pay(&wallet, 30_000).await.unwrap());
    let follow_up_tx = chain.last_broadcast();
    assert!(shares_a_coin(&follow_up_tx, &lost));
    assert_eq!(pay(&wallet, 20_000).await, Err(unsettled(follow_up)));
    assert_eq!(chain.broadcast_count(), 2);

    // The server never got it. A new send spends a coin of both: they share it.
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        rows_sorted(&wallet),
        "dropped:send:1,dropped:send:1".to_string()
    );
    let third = accepted(&pay(&wallet, 20_000).await.unwrap());
    let third_tx = chain.tx(third).unwrap();
    assert!(shares_a_coin(&third_tx, &lost) && shares_a_coin(&third_tx, &follow_up_tx));
    // The one a server took stands for the payment; the others are kept unlisted.
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    assert_eq!(retired_rows(&wallet), 2);
    // And the address is free: the payment has a settled outcome.
    let fourth = accepted(&pay(&wallet, 20_000).await.unwrap());
    assert!(!shares_a_coin(&chain.tx(fourth).unwrap(), &lost));
}

#[tokio::test]
async fn a_send_with_no_known_outcome_holds_its_address_until_it_is_settled() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000]).await;
    chain.plan_broadcasts(&[FakeBroadcast::AcceptAndLoseReply]);
    let first = txid(&pay(&wallet, 30_000).await.unwrap());
    // Paying again now could pay twice: the first may be on its way.
    assert_eq!(pay(&wallet, 30_000).await, Err(unsettled(first)));
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    accepted(&pay(&wallet, 30_000).await.unwrap());
}

// ── Every version of a payment ──────────────────────────────────────────

#[tokio::test]
async fn a_new_send_spends_a_coin_of_every_dropped_payment_to_the_address() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000, 100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    // Two payments to one address, each accepted when it was made, on a coin each.
    let one = accepted(&pay(&wallet, 95_000).await.unwrap());
    let one_tx = chain.last_broadcast();
    let two = accepted(&pay(&wallet, 95_000).await.unwrap());
    let two_tx = chain.last_broadcast();
    assert!(!shares_a_coin(&one_tx, &two_tx));
    chain.drop_tx(one);
    chain.drop_tx(two);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1,dropped:send:1");

    // A coin of one of them is not enough.
    let coin_of_one: Vec<OutPoint> = inputs(&one_tx).into_iter().collect();
    let refused = wallet
        .clone()
        .send_to_address(recipient(), 20_000, rate(1), named(&coin_of_one))
        .await;
    assert_eq!(refused, Err(dropped(two)));
    // The wallet's own choice takes one of each.
    let third = accepted(&pay(&wallet, 20_000).await.unwrap());
    let third_tx = chain.tx(third).unwrap();
    assert!(shares_a_coin(&third_tx, &one_tx) && shares_a_coin(&third_tx, &two_tx));
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    assert_eq!(retired_rows(&wallet), 2);
}

#[tokio::test]
async fn a_dropped_follow_up_of_a_dropped_payment_is_guarded_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, lost) =
        with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000, 100_000]).await;
    let follow_up = accepted(&pay(&wallet, 30_000).await.unwrap());
    let follow_up_tx = chain.last_broadcast();
    assert!(shares_a_coin(&follow_up_tx, &lost));
    assert_eq!(retired_rows(&wallet), 1);
    chain.drop_tx(follow_up);
    wallet.clone().sync().await.unwrap();
    // The follow-up is listed as dropped; the first one stays behind it, unlisted.
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    assert_eq!(retired_rows(&wallet), 1);

    let third = accepted(&pay(&wallet, 20_000).await.unwrap());
    let third_tx = chain.tx(third).unwrap();
    assert!(shares_a_coin(&third_tx, &lost) && shares_a_coin(&third_tx, &follow_up_tx));

    // A miner that kept the first one confirms it: the others can no longer be valid.
    assert!(chain.mine_tx(&lost, &[]));
    assert!(!chain.has_tx(third));
    wallet.clone().sync().await.unwrap();
    assert!(listed(&wallet)
        .await
        .contains(&lost.compute_txid().to_string()));
    assert!(!listed(&wallet).await.contains(&third.to_string()));
    assert!(pending(&wallet).await.is_empty());
    // The payment is made, once.
    accepted(&pay(&wallet, 20_000).await.unwrap());
}

#[tokio::test]
async fn a_version_that_left_the_list_is_guarded_when_the_one_after_it_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[50_000, 300_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let small = spendable(&wallet)
        .await
        .into_iter()
        .find(|coin| coin.value_sats == 50_000)
        .unwrap();
    let first = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), Some(vec![outpoint(&small)]))
            .await
            .unwrap(),
    );
    let lost = chain.last_broadcast();
    chain.drop_tx(first);
    wallet.clone().sync().await.unwrap();
    // The follow-up needs a second coin, a larger one.
    let follow_up = accepted(&pay(&wallet, 150_000).await.unwrap());
    let follow_up_tx = chain.last_broadcast();
    assert!(shares_a_coin(&follow_up_tx, &lost));
    assert_eq!(follow_up_tx.input.len(), 2);
    assert_eq!(stored_rows(&wallet), "accepted:send:1");
    chain.drop_tx(follow_up);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");

    // The first one is not listed any more, and a node may still have it. A coin of the
    // follow-up alone is not enough: the other one it spends would leave the first free.
    let other: Vec<OutPoint> = inputs(&follow_up_tx)
        .into_iter()
        .filter(|coin| !inputs(&lost).contains(coin))
        .collect();
    assert_eq!(
        wallet
            .clone()
            .send_to_address(recipient(), 20_000, rate(1), named(&other))
            .await,
        Err(dropped(follow_up))
    );
    let third = accepted(&pay(&wallet, 20_000).await.unwrap());
    let third_tx = chain.tx(third).unwrap();
    assert!(shares_a_coin(&third_tx, &lost) && shares_a_coin(&third_tx, &follow_up_tx));
}

#[tokio::test]
async fn dismissing_a_dropped_follow_up_dismisses_what_it_took_the_place_of() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, lost) =
        with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000, 100_000]).await;
    let follow_up = accepted(&pay(&wallet, 30_000).await.unwrap());
    chain.drop_tx(follow_up);
    wallet.clone().sync().await.unwrap();
    // The app lists one entry for the payment, and dismissing it ends the whole payment:
    // the first version is not left behind as a rule the app cannot see.
    assert_eq!(pending(&wallet).await.len(), 1);
    wallet
        .clone()
        .dismiss_dropped_broadcast(follow_up.to_string())
        .await
        .unwrap();
    assert!(pending(&wallet).await.is_empty());
    let free: Vec<OutPoint> = spendable(&wallet)
        .await
        .iter()
        .map(|coin| OutPoint::new(coin.txid.parse().unwrap(), coin.vout))
        .filter(|coin| !inputs(&lost).contains(coin))
        .collect();
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 20_000, rate(1), named(&free[..1]))
            .await
            .unwrap(),
    );
}

#[tokio::test]
async fn a_payment_is_done_with_when_its_transaction_is_six_blocks_deep() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, lost) =
        with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000, 100_000]).await;
    let follow_up = accepted(&pay(&wallet, 30_000).await.unwrap());
    let height = chain.confirm(follow_up);
    wallet.clone().sync().await.unwrap();
    // Confirmed, the payment is settled, and its rows wait for a reorg.
    assert_eq!(stored_rows(&wallet), "confirmed:send:1");
    assert_eq!(retired_rows(&wallet), 1);

    // A reorg takes it out and the server loses it: the payment is as it was after the
    // first drop, with both versions.
    chain.reorg_from(height);
    chain.drop_tx(follow_up);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
    let again = accepted(&pay(&wallet, 20_000).await.unwrap());
    assert!(shares_a_coin(&chain.tx(again).unwrap(), &lost));

    // Six deep, nothing of the payment is kept, and the address is free.
    chain.confirm(again);
    for _ in 0..5 {
        chain.mine();
    }
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "");
    assert_eq!(retired_rows(&wallet), 0);
    let next = accepted(&pay(&wallet, 20_000).await.unwrap());
    assert!(!shares_a_coin(&chain.tx(next).unwrap(), &lost));
}

#[tokio::test]
async fn a_dropped_payment_whose_coin_another_send_took_holds_its_address_until_that_is_deep() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, lost) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;
    let lost_txid = lost.compute_txid();
    // A payment to someone else takes the dropped one's coin, and confirms.
    let coin: Vec<OutPoint> = inputs(&lost).into_iter().collect();
    let other = accepted(
        &at_the_rate_named(rate(1), |rate| {
            wallet
                .clone()
                .send_to_address(address_of(7), 20_000, rate, named(&coin))
        })
        .await
        .unwrap(),
    );
    let height = chain.confirm(other);
    wallet.clone().sync().await.unwrap();
    assert!(pending(&wallet).await.is_empty());

    // The dropped one cannot confirm now, but a reorg could bring it back: until the
    // block is six deep a payment to its address is refused. The error names it, and the
    // app can dismiss it by that id though it is not listed.
    assert_eq!(pay(&wallet, 20_000).await, Err(dropped(lost_txid)));
    {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let (wallet, lost) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;
        let coin: Vec<OutPoint> = inputs(&lost).into_iter().collect();
        let other = accepted(
            &at_the_rate_named(rate(1), |rate| {
                wallet
                    .clone()
                    .send_to_address(address_of(7), 20_000, rate, named(&coin))
            })
            .await
            .unwrap(),
        );
        chain.confirm(other);
        wallet.clone().sync().await.unwrap();
        wallet
            .clone()
            .dismiss_dropped_broadcast(lost.compute_txid().to_string())
            .await
            .unwrap();
        accepted(&pay(&wallet, 20_000).await.unwrap());
    }

    // The reorg: the other payment is out and lost, and the dropped one is an entry again.
    chain.reorg_from(height);
    chain.drop_tx(other);
    wallet.clone().sync().await.unwrap();
    assert!(pending(&wallet).await.iter().any(
        |row| row.txid == lost_txid.to_string() && row.state == OnchainBroadcastState::Dropped
    ));
    let again = accepted(&pay(&wallet, 20_000).await.unwrap());
    assert!(shares_a_coin(&chain.tx(again).unwrap(), &lost));
}

#[tokio::test]
async fn a_dropped_payment_whose_coin_was_spent_six_blocks_deep_holds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, lost) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;
    let coin: Vec<OutPoint> = inputs(&lost).into_iter().collect();
    let other = accepted(
        &at_the_rate_named(rate(1), |rate| {
            wallet
                .clone()
                .send_to_address(address_of(7), 20_000, rate, named(&coin))
        })
        .await
        .unwrap(),
    );
    chain.confirm(other);
    for _ in 0..5 {
        chain.mine();
    }
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "");
    accepted(&pay(&wallet, 20_000).await.unwrap());
}

// ── Sends that waited while the payment changed ─────────────────────────

#[tokio::test]
async fn a_prepared_send_is_checked_again_when_it_is_broadcast() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let first = accepted(&pay(&wallet, 30_000).await.unwrap());
    // Prepared while the first payment stood, on the other coin.
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), 95_000, rate(1), None)
        .await
        .unwrap();
    chain.drop_tx(first);
    wallet.clone().sync().await.unwrap();
    // Now it would pay beside a dropped payment.
    assert_eq!(prepared.clone().broadcast().await, Err(dropped(first)));
    assert_eq!(chain.broadcast_count(), 1);
    assert_eq!(wallet.held_for_test(), (0, 0));
    assert_eq!(stored_rows(&wallet), "dropped:send:1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_prepared_sends_to_one_address_do_not_both_go_out_unsettled() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000]).await;
    let one = wallet
        .clone()
        .prepare_send_to_address(recipient(), 30_000, rate(1), None)
        .await
        .unwrap();
    let two = wallet
        .clone()
        .prepare_send_to_address(recipient(), 30_000, rate(1), None)
        .await
        .unwrap();
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let first = txid(&one.broadcast().await.unwrap());
    assert_eq!(two.clone().broadcast().await, Err(unsettled(first)));
    assert_eq!(chain.broadcast_count(), 1);
}

// ── Fee bumps and rebroadcasts make no new payment ──────────────────────

#[tokio::test]
async fn fee_bumps_and_rebroadcasts_of_a_guarded_payment_are_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, lost) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;
    let lost_txid = lost.compute_txid();

    // Sending the dropped one again is the same transaction.
    resent(
        &wallet
            .clone()
            .rebroadcast_transaction(lost_txid.to_string())
            .await
            .unwrap(),
    );
    assert_eq!(stored_rows(&wallet), "accepted:send:2");
    chain.drop_tx(lost_txid);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send:2");

    // A bump of it spends all its coins, so both cannot confirm.
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let bump = txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(lost_txid.to_string(), rate(5))
            .await
            .unwrap(),
    );
    let bump_tx = chain.last_broadcast();
    assert!(inputs(&bump_tx).is_superset(&inputs(&lost)));
    // The bump is the same payment, and its outcome is not known: the address waits.
    assert_eq!(pay(&wallet, 20_000).await, Err(unsettled(bump)));
    wallet.clone().sync().await.unwrap();
    // A bump of the bump is allowed as well.
    let again = accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(bump.to_string(), rate(12))
            .await
            .unwrap(),
    );
    assert!(inputs(&chain.tx(again).unwrap()).is_superset(&inputs(&lost)));
    assert_eq!(stored_rows(&wallet), "accepted:rbf:1");
    accepted(&pay(&wallet, 20_000).await.unwrap());
}

// ── A lost fee bump and the transaction it replaced ─────────────────────

/// An accepted payment and `bumps` accepted fee bumps of it, the last of which the
/// server's mempool then loses with everything before it. Returns the versions, first
/// to last.
async fn with_a_lost_bump(
    dir: &std::path::Path,
    chain: &Arc<FakeChain>,
    bumps: usize,
) -> (Arc<OnchainWallet>, Vec<Transaction>) {
    let wallet = funded(dir, chain, &[100_000, 90_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let big = spendable(&wallet)
        .await
        .into_iter()
        .find(|coin| coin.value_sats == 100_000)
        .unwrap();
    let mut last = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 30_000, rate(1), Some(vec![outpoint(&big)]))
            .await
            .unwrap(),
    );
    let mut versions = vec![chain.last_broadcast()];
    for n in 0..bumps {
        last = accepted(
            &wallet
                .clone()
                .bump_fee_by_rbf(last.to_string(), rate(4 * (n as u64 + 1)))
                .await
                .unwrap(),
        );
        versions.push(chain.last_broadcast());
        wallet.clone().sync().await.unwrap();
    }
    // A restarted server: its mempool is empty. Other nodes keep what they have.
    chain.drop_tx(last);
    wallet.clone().sync().await.unwrap();
    (wallet, versions)
}

#[tokio::test]
async fn a_lost_fee_bump_does_not_bring_back_the_transaction_it_replaced() {
    for bumps in [1usize, 2, 4] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let (wallet, versions) = with_a_lost_bump(dir.path(), &chain, bumps).await;
        let last = versions.last().unwrap().compute_txid();
        for _ in 0..2 {
            // The bump is listed as dropped. What it replaced is not counted: no server
            // has it, so its change is not there to spend.
            assert_eq!(stored_rows(&wallet), "dropped:rbf:1", "{bumps} bumps");
            let counted = listed(&wallet).await;
            for (at, version) in versions.iter().enumerate() {
                assert!(
                    !counted.contains(&version.compute_txid().to_string()),
                    "{bumps} bumps: version {at} is counted"
                );
            }
            assert_eq!(balance(&wallet).await.total_sats, 190_000);
            assert_eq!(spendable(&wallet).await.len(), 2);
            wallet.clone().sync().await.unwrap();
        }

        // The address is guarded: a new payment spends the coin of all the versions.
        let prepared = at_the_rate_named(rate(1), |rate| {
            wallet
                .clone()
                .prepare_send_to_address(recipient(), 20_000, rate, None)
        })
        .await
        .unwrap();
        let spends: Vec<OutPoint> = prepared
            .inputs()
            .iter()
            .map(|coin| OutPoint::new(coin.txid.parse().unwrap(), coin.vout))
            .collect();
        for version in &versions {
            assert!(spends.iter().any(|coin| inputs(version).contains(coin)));
        }
        prepared.cancel().await.unwrap();
        let other: Vec<OutPoint> = spendable(&wallet)
            .await
            .iter()
            .filter(|coin| coin.value_sats == 90_000)
            .map(|coin| OutPoint::new(coin.txid.parse().unwrap(), coin.vout))
            .collect();
        assert_eq!(
            wallet
                .clone()
                .send_to_address(recipient(), 20_000, rate(1), named(&other))
                .await,
            Err(dropped(last))
        );
        // And the lost bump can be bumped.
        let again = accepted(
            &wallet
                .clone()
                .bump_fee_by_rbf(last.to_string(), rate(60))
                .await
                .unwrap(),
        );
        assert!(inputs(&chain.tx(again).unwrap()).is_superset(&inputs(&versions[0])));
        assert_eq!(stored_rows(&wallet), "accepted:rbf:1");
    }
}

#[tokio::test]
async fn a_second_payment_after_a_lost_fee_bump_cannot_confirm_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, versions) = with_a_lost_bump(dir.path(), &chain, 1).await;
    let second = accepted(&pay(&wallet, 30_000).await.unwrap());
    let second_tx = chain.tx(second).unwrap();
    for version in &versions {
        assert!(shares_a_coin(&second_tx, version));
    }
    // The node that kept the bump gets it mined. The second payment is gone with it.
    assert!(chain.mine_tx(&versions[1], &[]));
    assert!(!chain.has_tx(second));
    wallet.clone().sync().await.unwrap();
    let counted = listed(&wallet).await;
    assert!(counted.contains(&versions[1].compute_txid().to_string()));
    assert!(!counted.contains(&second.to_string()));
    // The recipient holds one payment.
    assert_eq!(
        balance(&wallet).await.total_sats,
        190_000 - 30_000 - fee_of(&chain, &versions[1])
    );
}

#[tokio::test]
async fn the_original_a_server_shows_again_stands_for_the_payment() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, versions) = with_a_lost_bump(dir.path(), &chain, 1).await;
    // A node relays the original back to the server.
    assert!(chain.relay(&versions[0]));
    wallet.clone().sync().await.unwrap();
    let original = versions[0].compute_txid();
    assert!(listed(&wallet).await.contains(&original.to_string()));
    // It is tracked again, and the payment has a transaction a server lists.
    let rows = pending(&wallet).await;
    assert!(rows.iter().any(
        |row| row.txid == original.to_string() && row.state == OnchainBroadcastState::Accepted
    ));
    accepted(&pay(&wallet, 20_000).await.unwrap());
}

#[tokio::test]
async fn the_guard_holds_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, versions) = with_a_lost_bump(dir.path(), &chain, 2).await;
    wallet.clone().stop().await.unwrap();
    drop(wallet);
    let wallet = open(dir.path(), &chain);
    wallet.set_eviction_grace_for_test(0);
    assert_eq!(stored_rows(&wallet), "dropped:rbf:1");
    assert_eq!(retired_rows(&wallet), 2);
    let second = accepted(&pay(&wallet, 30_000).await.unwrap());
    let second_tx = chain.tx(second).unwrap();
    for version in &versions {
        assert!(shares_a_coin(&second_tx, version));
    }
}

fn rows_sorted(wallet: &OnchainWallet) -> String {
    let rows = stored_rows(wallet);
    let mut rows: Vec<&str> = rows.split(',').collect();
    rows.sort_unstable();
    rows.join(",")
}

// ── Review round 4 ──────────────────────────────────────────────────────

/// A transaction of a stored row is never built again as it was: a new one on its coins
/// has to pay more than it, so it is another transaction. So a retired or dismissed
/// transaction cannot come back as a first attempt, whose refusal would delete its record.
#[tokio::test]
async fn a_retired_or_dismissed_transaction_is_never_built_again_as_it_was() {
    for dismiss in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded(dir.path(), &chain, &[100_000]).await;
        wallet.set_eviction_grace_for_test(0);
        let sent = accepted(
            &wallet
                .clone()
                .send_to_address(recipient(), 30_000, rate(1), None)
                .await
                .unwrap(),
        );
        let first = chain.last_broadcast();
        if dismiss {
            chain.drop_tx(sent);
            wallet.clone().sync().await.unwrap();
            wallet
                .clone()
                .dismiss_dropped_broadcast(sent.to_string())
                .await
                .unwrap();
        } else {
            // Replaced by a fee bump that the server then lost: retired, and counted
            // for its payment.
            let bump = accepted(
                &wallet
                    .clone()
                    .bump_fee_by_rbf(sent.to_string(), rate(3))
                    .await
                    .unwrap(),
            );
            wallet.clone().sync().await.unwrap();
            chain.drop_tx(bump);
            wallet.clone().sync().await.unwrap();
        }
        assert_eq!(retired_rows(&wallet), 1);

        // The same coin, address, amount and rate, as often as it takes for the change to
        // land where it did the first time: the transaction would be the first one.
        let broadcasts = chain.broadcast_count();
        let mut named = None;
        for _ in 0..16 {
            let again = wallet
                .clone()
                .prepare_send_to_address(recipient(), 30_000, rate(1), None)
                .await;
            let Err(OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu }) = again else {
                panic!("built again: {:?}", again.map(|prepared| prepared.txid()));
            };
            named = Some(min_sat_per_kwu);
        }
        assert_eq!(chain.broadcast_count(), broadcasts);
        // At the rate named it pays more, so a refusal of it says nothing about the
        // first one, whose record stays.
        let min = OnchainFeeRate {
            sat_per_kwu: named.unwrap(),
        };
        chain.plan_broadcasts(&[FakeBroadcast::Reject(Rejection::MissingInputs)]);
        let result = wallet
            .clone()
            .send_to_address(recipient(), 30_000, min, None)
            .await
            .unwrap();
        assert!(matches!(result, OnchainSendResult::Rejected { .. }));
        assert_ne!(txid(&result), sent);
        assert_eq!(retired_rows(&wallet), 1);
        // A miner that kept the first one confirms it, and the wallet lists it.
        assert!(chain.mine_tx(&first, &[]));
        wallet.clone().sync().await.unwrap();
        assert!(listed(&wallet).await.contains(&sent.to_string()));
    }
}

fn state_of(rows: &[OnchainPendingBroadcast], txid: Txid) -> Option<OnchainBroadcastState> {
    rows.iter()
        .find(|row| row.txid == txid.to_string())
        .map(|row| row.state)
}

/// Syncs as an app does over some minutes: each sync a minute after the one before.
async fn spaced_syncs(wallet: &Arc<OnchainWallet>, count: usize) {
    for _ in 0..count {
        wallet.age_misses_for_test(60);
        wallet.clone().sync().await.unwrap();
    }
}

#[tokio::test]
async fn an_original_behind_a_lost_fee_bump_is_not_listed_as_accepted_when_the_server_has_neither()
{
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 90_000, 80_000]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    let first = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 30_000, rate(1), None)
            .await
            .unwrap(),
    );
    let first_tx = chain.last_broadcast();
    wallet.clone().sync().await.unwrap();
    // The bump reaches the server; its answer is lost.
    chain.plan_broadcasts(&[FakeBroadcast::AcceptAndLoseReply]);
    let bump = txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(first.to_string(), rate(5))
            .await
            .unwrap(),
    );
    let bump_tx = chain.last_broadcast();
    // The server restarts with an empty mempool. Other nodes keep the bump.
    chain.drop_tx(bump);
    assert!(!chain.has_tx(first) && !chain.has_tx(bump));
    spaced_syncs(&wallet, 2).await;

    // The wallets fall back to the original when the bump goes. The server has neither,
    // so neither is listed as accepted, and the payment is not settled.
    let rows = pending(&wallet).await;
    assert_eq!(state_of(&rows, bump), Some(OnchainBroadcastState::Dropped));
    assert_eq!(state_of(&rows, first), Some(OnchainBroadcastState::Dropped));
    assert!(!listed(&wallet).await.contains(&first.to_string()));
    assert_eq!(balance(&wallet).await.total_sats, 270_000);

    // A second payment to the address shares a coin with both.
    let second = accepted(&pay(&wallet, 20_000).await.unwrap());
    let second_tx = chain.last_broadcast();
    assert_eq!(second_tx.compute_txid(), second);
    assert!(shares_a_coin(&second_tx, &first_tx));
    assert!(shares_a_coin(&second_tx, &bump_tx));
    // A miner that kept the bump confirms it: the second payment cannot confirm too.
    assert!(chain.mine_tx(&bump_tx, &[]));
    assert!(!chain.mine_tx(&second_tx, &[]));

    // A server that lists the original again brings it back.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    let first = accepted(&pay(&wallet, 30_000).await.unwrap());
    let first_tx = chain.last_broadcast();
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let bump = txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(first.to_string(), rate(5))
            .await
            .unwrap(),
    );
    chain.drop_tx(first);
    spaced_syncs(&wallet, 2).await;
    let rows = pending(&wallet).await;
    assert_eq!(state_of(&rows, first), Some(OnchainBroadcastState::Dropped));
    assert_eq!(state_of(&rows, bump), Some(OnchainBroadcastState::Dropped));
    assert!(chain.relay(&first_tx));
    wallet.clone().sync().await.unwrap();
    let rows = pending(&wallet).await;
    assert_eq!(
        state_of(&rows, first),
        Some(OnchainBroadcastState::Accepted)
    );
    assert!(listed(&wallet).await.contains(&first.to_string()));
}

#[tokio::test]
async fn a_follow_up_with_a_child_and_a_lost_bump_of_the_child_stays_guarded_through_an_outage() {
    for bump_plan in [
        Some(FakeBroadcast::Lose),
        Some(FakeBroadcast::AcceptAndLoseReply),
        None,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded(dir.path(), &chain, &[100_000, 90_000, 80_000, 70_000]).await;
        wallet.set_eviction_grace_for_test(0);
        wallet.set_misses_before_drop_for_test(2);
        let first = accepted(&pay(&wallet, 30_000).await.unwrap());
        let first_tx = chain.last_broadcast();
        chain.drop_tx(first);
        spaced_syncs(&wallet, 3).await;
        // The follow-up, a child that pays for it, and a bump of the child.
        let second = accepted(&pay(&wallet, 30_000).await.unwrap());
        let second_tx = chain.last_broadcast();
        assert!(shares_a_coin(&second_tx, &first_tx));
        let child = txid(
            &wallet
                .clone()
                .accelerate_by_cpfp(second.to_string(), Some(rate(60)), None)
                .await
                .unwrap(),
        );
        let mut versions = vec![first, second, child];
        if let Some(plan) = bump_plan {
            chain.plan_broadcasts(&[plan]);
            let bump = wallet
                .clone()
                .bump_fee_by_rbf(child.to_string(), rate(90))
                .await
                .unwrap();
            versions.push(txid(&bump));
        }
        wallet.clone().sync().await.unwrap();
        // The server loses everything unconfirmed. Other nodes keep the follow-up.
        for txid in &versions {
            chain.drop_tx(*txid);
        }
        spaced_syncs(&wallet, 3).await;
        let rows = pending(&wallet).await;
        assert!(
            rows.iter()
                .all(|row| row.state == OnchainBroadcastState::Dropped),
            "{bump_plan:?}: {rows:?}"
        );
        assert_eq!(balance(&wallet).await.total_sats, 340_000, "{bump_plan:?}");

        // A third payment to the address shares a coin with the first two.
        let third = accepted(&pay(&wallet, 20_000).await.unwrap());
        let third_tx = chain.last_broadcast();
        assert_eq!(third_tx.compute_txid(), third);
        assert!(shares_a_coin(&third_tx, &first_tx), "{bump_plan:?}");
        assert!(shares_a_coin(&third_tx, &second_tx), "{bump_plan:?}");
        assert!(chain.mine_tx(&second_tx, &[]));
        assert!(!chain.mine_tx(&third_tx, &[]));
    }
}

#[tokio::test]
async fn a_lost_follow_up_leaves_the_list_when_the_server_lists_the_older_version_again() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 90_000, 80_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let first = accepted(&pay(&wallet, 30_000).await.unwrap());
    let first_tx = chain.last_broadcast();
    // A blip: the server's mempool is empty for one sync.
    chain.drop_tx(first);
    wallet.clone().sync().await.unwrap();
    // The user sends again. The transaction never arrives.
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let second = txid(&pay(&wallet, 30_000).await.unwrap());
    let second_tx = chain.last_broadcast();
    assert!(shares_a_coin(&first_tx, &second_tx));
    // The blip is over: the server has the first one again.
    assert!(chain.relay(&first_tx));
    for _ in 0..3 {
        wallet.clone().sync().await.unwrap();
        // The app could do nothing with the second: it cannot be sent again or bumped
        // over the first. It is listed no more, and kept as a version of the payment.
        let rows = pending(&wallet).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(
            state_of(&rows, first),
            Some(OnchainBroadcastState::Accepted)
        );
        assert_eq!(stored_rows(&wallet), "accepted:send:1");
        assert_eq!(retired_rows(&wallet), 1);
    }
    // The server loses the first again. A new payment shares a coin with both, so a
    // node that got the second after all cannot confirm it beside the new one.
    chain.drop_tx(first);
    wallet.clone().sync().await.unwrap();
    let third = accepted(&pay(&wallet, 30_000).await.unwrap());
    let third_tx = chain.last_broadcast();
    assert_eq!(third_tx.compute_txid(), third);
    assert!(shares_a_coin(&third_tx, &first_tx));
    assert!(shares_a_coin(&third_tx, &second_tx));
    let _ = second;
}

#[tokio::test]
async fn a_refusal_never_names_a_transaction_the_server_lists() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(
        dir.path(),
        &chain,
        &[50_000, 40_000, 100_000, 90_000, 80_000],
    )
    .await;
    wallet.set_eviction_grace_for_test(0);
    let coins = spendable(&wallet).await;
    let named = |sats: &[u64]| {
        Some(
            sats.iter()
                .map(|sats| outpoint(coins.iter().find(|coin| coin.value_sats == *sats).unwrap()))
                .collect::<Vec<_>>(),
        )
    };
    // Two payments to the address, from different coins.
    let one = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 80_000, rate(1), named(&[50_000, 40_000]))
            .await
            .unwrap(),
    );
    let two = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 30_000, rate(1), named(&[100_000]))
            .await
            .unwrap(),
    );
    let two_tx = chain.last_broadcast();
    chain.drop_tx(one);
    chain.drop_tx(two);
    wallet.clone().sync().await.unwrap();
    // One send that follows both up, lost too.
    let both = accepted(&pay(&wallet, 20_000).await.unwrap());
    chain.drop_tx(both);
    wallet.clone().sync().await.unwrap();
    // The server gets payment two back from another node: that payment is settled.
    assert!(chain.relay(&two_tx));
    wallet.clone().sync().await.unwrap();
    // A fee bump of it never arrives, and leaves the list.
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let lost_bump = txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(two.to_string(), rate(8))
            .await
            .unwrap(),
    );
    spaced_syncs(&wallet, 2).await;
    let rows = pending(&wallet).await;
    assert_eq!(state_of(&rows, two), Some(OnchainBroadcastState::Accepted));
    assert_eq!(state_of(&rows, lost_bump), None);
    // A follow-up of payment one alone, lost as well.
    let follow = accepted(&pay(&wallet, 20_000).await.unwrap());
    chain.drop_tx(follow);
    wallet.clone().sync().await.unwrap();

    // A payment from named coins that leaves out a coin of the joint follow-up. The
    // refusal names a transaction of the payment that is open: not payment two, which a
    // server lists, and not its lost fee bump, whose dismissal would free nothing.
    let mut refusals = 0;
    for _ in 0..6 {
        let rows = pending(&wallet).await;
        let refused = wallet
            .clone()
            .send_to_address(recipient(), 20_000, rate(1), named(&[40_000, 80_000]))
            .await;
        let Err(OnchainWalletError::DroppedBroadcastPaysAddress { txid }) = refused else {
            break;
        };
        refusals += 1;
        assert_ne!(txid, two.to_string());
        assert_ne!(txid, lost_bump.to_string());
        let state = rows
            .iter()
            .find(|row| row.txid == txid)
            .map(|row| row.state);
        assert_ne!(state, Some(OnchainBroadcastState::Accepted), "{txid}");
        // What the error says to do works, and gets the app further.
        wallet
            .clone()
            .dismiss_dropped_broadcast(txid)
            .await
            .unwrap();
    }
    assert!((1..6).contains(&refusals), "{refusals}");
    // Payment two is still the server's and still listed.
    let rows = pending(&wallet).await;
    assert_eq!(state_of(&rows, two), Some(OnchainBroadcastState::Accepted));
}

#[tokio::test]
async fn a_dismissal_takes_the_earlier_version_that_lost_to_a_block() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 60_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let coins = spendable(&wallet).await;
    let first_coin = coins
        .iter()
        .find(|coin| coin.value_sats == 100_000)
        .map(outpoint)
        .unwrap();
    // A payment, and a fee bump of it that never arrives.
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 30_000, rate(1), Some(vec![first_coin.clone()]))
            .await
            .unwrap(),
    );
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let bump = txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(5))
            .await
            .unwrap(),
    );
    // The server loses the original too, and a payment to someone else takes the coin
    // and confirms.
    chain.drop_tx(original);
    wallet.clone().sync().await.unwrap();
    assert_eq!(rows_sorted(&wallet), "dropped:rbf:1,dropped:send:1");
    let other = accepted(
        &at_the_rate_named(rate(1), |rate| {
            wallet.clone().send_to_address(
                address_of(0x44),
                20_000,
                rate,
                Some(vec![first_coin.clone()]),
            )
        })
        .await
        .unwrap(),
    );
    chain.confirm(other);
    wallet.clone().sync().await.unwrap();
    // Neither can confirm now, and neither is listed. A reorg could bring them back, so
    // both hold the address until that block is deep.
    assert!(pending(&wallet).await.is_empty());
    assert!(matches!(
        wallet
            .clone()
            .send_to_address(recipient(), 30_000, rate(1), None)
            .await,
        Err(OnchainWalletError::DroppedBroadcastPaysAddress { .. })
    ));

    // The app gives the bump up. The original it replaced goes with it: the app has no
    // list to find it in.
    wallet
        .clone()
        .dismiss_dropped_broadcast(bump.to_string())
        .await
        .unwrap();
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 30_000, rate(1), None)
            .await
            .unwrap(),
    );
}

#[tokio::test]
async fn a_dismissal_leaves_the_earlier_version_that_is_in_a_block() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 60_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 30_000, rate(1), None)
            .await
            .unwrap(),
    );
    let sent = chain.last_broadcast();
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let bump = txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(5))
            .await
            .unwrap(),
    );
    // A miner has the original, and it confirms.
    chain.drop_tx(original);
    assert!(chain.mine_tx(&sent, &[]));
    wallet.clone().sync().await.unwrap();
    assert!(pending(&wallet).await.is_empty());

    // The bump lost for good. Giving it up changes nothing for the payment: it is paid,
    // and a new send to the address is a new payment.
    wallet
        .clone()
        .dismiss_dropped_broadcast(bump.to_string())
        .await
        .unwrap();
    assert!(stored_rows(&wallet).contains("confirmed:send:1"));
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 30_000, rate(1), None)
            .await
            .unwrap(),
    );
}

#[tokio::test]
async fn a_send_after_a_dismissed_one_came_back_and_was_dropped_again_shares_a_coin_with_both() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[50_000, 60_000, 70_000, 80_000]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);

    // The first never arrives, is dropped and dismissed.
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let first = txid(&pay(&wallet, 20_000).await.unwrap());
    let first_tx = chain.last_broadcast();
    spaced_syncs(&wallet, 2).await;
    assert_eq!(
        state_of(&pending(&wallet).await, first),
        Some(OnchainBroadcastState::Dropped)
    );
    wallet
        .clone()
        .dismiss_dropped_broadcast(first.to_string())
        .await
        .unwrap();

    // The second, made while the first is dismissed, is dropped too.
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let second = txid(&pay(&wallet, 20_000).await.unwrap());
    let second_tx = chain.last_broadcast();
    spaced_syncs(&wallet, 2).await;
    assert_eq!(
        state_of(&pending(&wallet).await, second),
        Some(OnchainBroadcastState::Dropped)
    );

    // A server lists the dismissed one again, and then loses it again.
    assert!(chain.relay(&first_tx));
    wallet.clone().sync().await.unwrap();
    chain.drop_tx(first);
    spaced_syncs(&wallet, 2).await;

    chain.plan_broadcasts(&[FakeBroadcast::Accept]);
    accepted(&pay(&wallet, 20_000).await.unwrap());
    let third_tx = chain.last_broadcast();
    assert!(shares_a_coin(&first_tx, &third_tx));
    assert!(shares_a_coin(&second_tx, &third_tx));
}

// ── A sync with only some of its lookups answered ───────────────────────

/// An original the server lost and two fee bumps of it that never arrived, in a wallet
/// with `fillers` other lost sends. `spare` is a confirmed coin none of them spends.
struct BehindTwoBumps {
    _dir: tempfile::TempDir,
    chain: Arc<FakeChain>,
    wallet: Arc<OnchainWallet>,
    original: Txid,
    bumps: [Txid; 2],
    spare: OnchainOutPoint,
}

async fn behind_two_lost_bumps(extra: u64, fillers: usize) -> BehindTwoBumps {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let mut coins = vec![100_000, 100_000];
    coins.extend(std::iter::repeat_n(30_000, fillers));
    let wallet = funded(dir.path(), &chain, &coins).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    let large: Vec<OnchainWalletUtxo> = spendable(&wallet)
        .await
        .into_iter()
        .filter(|coin| coin.value_sats == 100_000)
        .collect();
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(
                recipient(),
                40_000 + extra,
                rate(1),
                Some(vec![outpoint(&large[0])]),
            )
            .await
            .unwrap(),
    );
    chain.plan_broadcasts(&[FakeBroadcast::Lose, FakeBroadcast::Lose]);
    let first = txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(3))
            .await
            .unwrap(),
    );
    let second = txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(first.to_string(), rate(6))
            .await
            .unwrap(),
    );
    let small: Vec<OnchainWalletUtxo> = spendable(&wallet)
        .await
        .into_iter()
        .filter(|coin| coin.value_sats == 30_000)
        .collect();
    assert_eq!(small.len(), fillers);
    for (index, coin) in small.iter().enumerate() {
        chain.plan_broadcasts(&[FakeBroadcast::Lose]);
        wallet
            .clone()
            .send_all_to_address(
                address_of(u8::try_from(index).unwrap() + 20),
                rate(1),
                Some(vec![outpoint(coin)]),
            )
            .await
            .unwrap();
    }
    // The server's mempool loses the original: a restart, a full mempool.
    chain.drop_tx(original);
    BehindTwoBumps {
        _dir: dir,
        chain,
        wallet,
        original,
        bumps: [first, second],
        spare: outpoint(&large[1]),
    }
}

impl BehindTwoBumps {
    /// No server has a transaction of the payment and none is in a block: it is not
    /// listed as accepted, and a second payment to the address from another coin, which
    /// could confirm beside a fee bump some node kept, is refused.
    async fn assert_not_settled(&self) {
        let rows = pending(&self.wallet).await;
        for txid in [self.original, self.bumps[0], self.bumps[1]] {
            assert_eq!(
                state_of(&rows, txid),
                Some(OnchainBroadcastState::Dropped),
                "{rows:?}"
            );
            assert!(!listed(&self.wallet).await.contains(&txid.to_string()));
        }
        let quote = self
            .wallet
            .clone()
            .calculate_total_fee(recipient(), 20_000, rate(1), Some(vec![self.spare.clone()]))
            .await;
        assert!(
            matches!(
                quote,
                Err(OnchainWalletError::DroppedBroadcastPaysAddress { .. })
            ),
            "{quote:?}"
        );
    }
}

#[tokio::test]
async fn an_original_behind_two_lost_bumps_is_dropped_by_a_sync_whose_connection_fails_midway() {
    for extra in 0..60 {
        let case = behind_two_lost_bumps(extra, 0).await;
        // The lookups go in txid order: the last bump has to be asked about first.
        if case.bumps[1] > case.original || case.bumps[1] > case.bumps[0] {
            continue;
        }
        case.wallet.clone().sync().await.unwrap();
        // A minute later the first lookup is answered, then the connection fails.
        case.wallet.age_misses_for_test(60);
        *case.chain.lookups_before_failure.lock().unwrap() = Some(1);
        case.chain.lookups.lock().unwrap().clear();
        case.wallet.clone().sync().await.unwrap();
        *case.chain.lookups_before_failure.lock().unwrap() = None;
        // The second lookup is the one that failed.
        let asked = case.chain.lookups.lock().unwrap().clone();
        assert_eq!(asked.len(), 2);
        assert_eq!(asked.first(), Some(&case.bumps[1]));
        case.assert_not_settled().await;
        return;
    }
    panic!("no amount gave the order");
}

#[tokio::test]
async fn an_original_behind_two_lost_bumps_is_dropped_by_a_sync_that_asks_about_some() {
    use super::super::wallet::send_for_test::MAX_LOOKUPS_PER_SYNC;
    // Twice what one sync asks about, so every other sync asks about the same half.
    let fillers = 2 * MAX_LOOKUPS_PER_SYNC - 3;
    for extra in 0..60 {
        let case = behind_two_lost_bumps(extra, fillers).await;
        let asked = |chain: &FakeChain| -> HashSet<Txid> {
            std::mem::take(&mut *chain.lookups.lock().unwrap())
                .into_iter()
                .collect()
        };
        asked(&case.chain);
        case.wallet.clone().sync().await.unwrap();
        let mut half = asked(&case.chain);
        assert_eq!(half.len(), MAX_LOOKUPS_PER_SYNC);
        // The last bump in one half, the original and the first bump in the other.
        let behind = [case.original, case.bumps[0]];
        if half.contains(&case.bumps[1]) == behind.iter().any(|txid| half.contains(txid))
            || half.contains(&behind[0]) != half.contains(&behind[1])
        {
            continue;
        }
        if !half.contains(&case.bumps[1]) {
            // The half with the last bump first.
            case.wallet.clone().sync().await.unwrap();
            half = asked(&case.chain);
        }
        assert!(half.contains(&case.bumps[1]));
        // The other half, then a minute later the half with the last bump again: it is
        // dropped, and nothing is asked about what it stood in front of.
        case.wallet.clone().sync().await.unwrap();
        case.wallet.age_misses_for_test(60);
        asked(&case.chain);
        case.wallet.clone().sync().await.unwrap();
        let last = asked(&case.chain);
        assert!(last.contains(&case.bumps[1]));
        assert!(!last.contains(&behind[0]) && !last.contains(&behind[1]));
        case.assert_not_settled().await;
        return;
    }
    panic!("no amount gave the order");
}

#[tokio::test]
async fn dismissing_a_dropped_original_dismisses_its_lost_fee_bump_that_left_the_list() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    let original = accepted(&pay(&wallet, 40_000).await.unwrap());
    let original_tx = chain.last_broadcast();
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let bump = txid(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(10))
            .await
            .unwrap(),
    );
    // The server lists the original: the lost bump leaves the list.
    spaced_syncs(&wallet, 2).await;
    assert_eq!(state_of(&pending(&wallet).await, bump), None);
    // Then the server loses the original too, and the app gives the payment up.
    chain.drop_tx(original);
    spaced_syncs(&wallet, 2).await;
    assert_eq!(
        state_of(&pending(&wallet).await, original),
        Some(OnchainBroadcastState::Dropped)
    );
    wallet
        .clone()
        .dismiss_dropped_broadcast(original.to_string())
        .await
        .unwrap();
    assert_eq!(
        wallet.store_for_test().query_for_test(
            "SELECT group_concat(state || ':' || kind) FROM (SELECT * FROM broadcasts ORDER BY kind)"
        ),
        "dismissed:rbf,dismissed:send"
    );

    // The address is free: a payment to it from the other coin is not refused for the
    // bump, which the app has no entry to dismiss.
    let spare: Vec<OnchainOutPoint> = spendable(&wallet)
        .await
        .iter()
        .map(outpoint)
        .filter(|coin| {
            !inputs(&original_tx)
                .iter()
                .any(|spent| spent.txid.to_string() == coin.txid && spent.vout == coin.vout)
        })
        .collect();
    assert_eq!(spare.len(), 1);
    let second = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 20_000, rate(1), Some(spare))
            .await
            .unwrap(),
    );
    assert!(chain.has_tx(second));
}

#[tokio::test]
async fn a_lost_payment_is_not_kept_accepted_by_a_later_child_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 90_000]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    let coins = spendable(&wallet).await;
    let coin = |sats: u64| outpoint(coins.iter().find(|coin| coin.value_sats == sats).unwrap());
    let parent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), Some(vec![coin(100_000)]))
            .await
            .unwrap(),
    );
    // The server loses the payment, and one sync misses it.
    chain.drop_tx(parent);
    wallet.clone().sync().await.unwrap();
    // Its change is sent on, which cannot arrive, and the answer is lost.
    let change = spendable(&wallet)
        .await
        .iter()
        .map(outpoint)
        .find(|coin| coin.txid == parent.to_string())
        .unwrap();
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let child = txid(
        &wallet
            .clone()
            .send_all_to_address(address_of(0x61), rate(1), Some(vec![change]))
            .await
            .unwrap(),
    );
    // The second miss of the payment is the first one of the child.
    wallet.age_misses_for_test(60);
    wallet.clone().sync().await.unwrap();
    let rows = pending(&wallet).await;
    for txid in [parent, child] {
        assert_eq!(
            state_of(&rows, txid),
            Some(OnchainBroadcastState::Dropped),
            "{rows:?}"
        );
    }
    let quote = wallet
        .clone()
        .calculate_total_fee(recipient(), 20_000, rate(1), Some(vec![coin(90_000)]))
        .await;
    assert!(
        matches!(
            quote,
            Err(OnchainWalletError::DroppedBroadcastPaysAddress { .. })
        ),
        "{quote:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_payment_is_not_kept_accepted_by_a_child_whose_broadcast_runs() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 90_000]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    let coins = spendable(&wallet).await;
    let coin = |sats: u64| outpoint(coins.iter().find(|coin| coin.value_sats == sats).unwrap());
    let parent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), Some(vec![coin(100_000)]))
            .await
            .unwrap(),
    );
    chain.drop_tx(parent);
    wallet.clone().sync().await.unwrap();
    let change = spendable(&wallet)
        .await
        .iter()
        .map(outpoint)
        .find(|coin| coin.txid == parent.to_string())
        .unwrap();
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let (started, release) = pause_next_broadcast(&chain);
    let sending = {
        let wallet = wallet.clone();
        tokio::spawn(async move {
            wallet
                .send_all_to_address(address_of(0x61), rate(1), Some(vec![change]))
                .await
        })
    };
    wait_for(started).await;
    // The second miss of the payment, while its child is on its way to the server.
    wallet.age_misses_for_test(60);
    wallet.clone().sync().await.unwrap();
    let pay_again = || {
        wallet
            .clone()
            .calculate_total_fee(recipient(), 20_000, rate(1), Some(vec![coin(90_000)]))
    };
    assert_eq!(
        state_of(&pending(&wallet).await, parent),
        Some(OnchainBroadcastState::Unknown)
    );
    let quote = pay_again().await;
    assert!(
        matches!(
            quote,
            Err(OnchainWalletError::UnsettledBroadcastPaysAddress { .. })
        ),
        "{quote:?}"
    );
    // The child's answer is lost: nothing changes until the next sync drops both.
    release.send(()).unwrap();
    let child = txid(&sending.await.unwrap().unwrap());
    let quote = pay_again().await;
    assert!(
        matches!(
            quote,
            Err(OnchainWalletError::UnsettledBroadcastPaysAddress { .. })
        ),
        "{quote:?}"
    );
    wallet.clone().sync().await.unwrap();
    let rows = pending(&wallet).await;
    for txid in [parent, child] {
        assert_eq!(
            state_of(&rows, txid),
            Some(OnchainBroadcastState::Dropped),
            "{rows:?}"
        );
    }
}
