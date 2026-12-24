//! A payment is not paid twice: the cases of the rule that a new send to an address shares
//! a coin with every transaction of a payment to it that may still confirm.
//! `payments.rs` checks the same rule on random histories.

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
