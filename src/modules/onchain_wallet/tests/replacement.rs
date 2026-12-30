//! What a transaction pays when coins it spends are also spent by a transaction this
//! wallet handed out earlier, and which coins a payment takes around those.
//!
//! The wallet never pays more than the rate it is asked for. When a node that kept the
//! earlier transaction would ask for more, every call fails with `ReplacementFeeTooLow`
//! and the rate that would do. `fee_rule.rs` checks the same on random histories.

use std::sync::Arc;

use bitcoin::{OutPoint, Transaction};

use super::super::errors::OnchainWalletError;
use super::super::types::*;
use super::super::wallet::{OnchainWallet, PreparedOnchainSend};
use super::send::*;
use super::support::*;

fn kwu(sat_per_kwu: u64) -> OnchainFeeRate {
    OnchainFeeRate { sat_per_kwu }
}

fn vsize(tx: &Transaction) -> u64 {
    tx.vsize() as u64
}

fn min_rate(error: OnchainWalletError) -> u64 {
    match error {
        OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu } => min_sat_per_kwu,
        other => panic!("{other:?}"),
    }
}

/// The most a transaction of `tx`'s shape pays at `sat_per_kwu` when it has change: the
/// fee is set for signatures of the largest size, 16 units per input more than the
/// smallest, and rounded up.
fn most_at_rate(tx: &Transaction, sat_per_kwu: u64) -> u64 {
    (sat_per_kwu * (tx.weight().to_wu() + 16 * tx.input.len() as u64 + 16)).div_ceil(1000) + 2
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

fn shares_a_coin(prepared: &PreparedOnchainSend, tx: &Transaction) -> bool {
    prepared.inputs().iter().any(|input| {
        tx.input.iter().any(|spent| {
            spent.previous_output.txid.to_string() == input.txid
                && spent.previous_output.vout == input.vout
        })
    })
}

// ── Many versions of one payment ────────────────────────────────────────

#[tokio::test]
async fn thirty_fee_bumps_of_one_payment_each_pay_the_rate_asked_for() {
    for sync_between in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded(dir.path(), &chain, &[100_000_000]).await;
        let mut txid = accepted(
            &wallet
                .clone()
                .send_to_address(recipient(), 50_000, rate(1), None)
                .await
                .unwrap(),
        );
        let mut last_fee = fee_of(&chain, &chain.last_broadcast());
        for bump in 1..=30u64 {
            if sync_between {
                wallet.clone().sync().await.unwrap();
            }
            // 2 sat/vB more each time: more than the last one paid plus the relay of
            // the new one, so no bump needs more than it asks for.
            let asked = rate(1 + 2 * bump);
            let result = wallet
                .clone()
                .bump_fee_by_rbf(txid.to_string(), asked)
                .await
                .unwrap_or_else(|error| panic!("bump {bump}: {error:?}"));
            txid = accepted(&result);
            let sent = chain.last_broadcast();
            let fee = fee_of(&chain, &sent);
            assert!(
                fee <= most_at_rate(&sent, asked.sat_per_kwu),
                "bump {bump} pays {fee} at {} sat/kwu",
                asked.sat_per_kwu
            );
            assert!(fee * 1000 >= asked.sat_per_kwu * sent.weight().to_wu());
            assert!(fee >= last_fee + vsize(&sent), "bump {bump}");
            last_fee = fee;
        }
        // Thirty bumps cost what the last one paid.
        assert_eq!(
            balance(&wallet).await.total_sats,
            100_000_000 - 50_000 - last_fee
        );

        // One step that is too small is refused with the rate that would do, which is
        // the last rate and 1 sat/vB for the relay of the new one.
        let error = wallet
            .clone()
            .bump_fee_by_rbf(txid.to_string(), kwu(61 * 250 + 100))
            .await
            .unwrap_err();
        let min = min_rate(error);
        assert!(min > 61 * 250 + 250 && min < 61 * 250 + 250 + 40, "{min}");
        let result = wallet
            .clone()
            .bump_fee_by_rbf(txid.to_string(), kwu(min))
            .await
            .unwrap();
        accepted(&result);
        let sent = chain.last_broadcast();
        assert!(fee_of(&chain, &sent) <= most_at_rate(&sent, min));
    }
}

#[tokio::test]
async fn thirty_lost_fee_bumps_ask_for_the_best_paid_of_them_and_no_more() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let mut txid = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 50_000, rate(1), None)
            .await
            .unwrap(),
    );
    // Each bump is lost by the server and dropped by a sync before the next one, so
    // every version stays a transaction some node may hold.
    let mut best = 0;
    for bump in 1..=30u64 {
        chain.drop_tx(txid);
        wallet.clone().sync().await.unwrap();
        let result = wallet
            .clone()
            .bump_fee_by_rbf(txid.to_string(), rate(1 + 2 * bump))
            .await
            .unwrap_or_else(|error| panic!("bump {bump}: {error:?}"));
        txid = accepted(&result);
        let sent = chain.last_broadcast();
        best = fee_of(&chain, &sent);
        assert!(best <= most_at_rate(&sent, rate(1 + 2 * bump).sat_per_kwu));
    }
    chain.drop_tx(txid);
    wallet.clone().sync().await.unwrap();
    // A new payment to the address replaces all thirty-one. They share one coin, so no
    // node holds two of them: it asks for the best paid, not for the sum.
    let error = wallet
        .clone()
        .send_to_address(recipient(), 50_000, rate(1), None)
        .await
        .unwrap_err();
    let min = min_rate(error);
    let sent_at = wallet
        .clone()
        .send_to_address(recipient(), 50_000, kwu(min), None)
        .await
        .unwrap();
    accepted(&sent_at);
    let sent = chain.last_broadcast();
    let fee = fee_of(&chain, &sent);
    assert!(fee >= best + vsize(&sent));
    assert!(fee <= best + vsize(&sent) + 30, "{fee} for {best}");
    assert!(fee <= most_at_rate(&sent, min));
}

#[tokio::test]
async fn a_send_over_several_payments_with_many_versions_pays_the_best_of_each() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(
        dir.path(),
        &chain,
        &[1_000_000, 1_000_000, 1_000_000, 1_000_000],
    )
    .await;
    wallet.set_eviction_grace_for_test(0);
    let coins: Vec<OutPoint> = spendable(&wallet)
        .await
        .iter()
        .map(|coin| OutPoint::new(coin.txid.parse().unwrap(), coin.vout))
        .collect();
    // Three payments to one address, each from its own coin, each bumped six times.
    let mut best = Vec::new();
    let mut last = Vec::new();
    for (payment, coin) in coins.iter().take(3).enumerate() {
        let mut txid = accepted(
            &wallet
                .clone()
                .send_to_address(
                    recipient(),
                    40_000,
                    rate(1),
                    named(std::slice::from_ref(coin)),
                )
                .await
                .unwrap(),
        );
        for bump in 1..=6u64 {
            let asked = rate(1 + (2 + payment as u64) * bump);
            txid = accepted(
                &wallet
                    .clone()
                    .bump_fee_by_rbf(txid.to_string(), asked)
                    .await
                    .unwrap(),
            );
        }
        best.push(fee_of(&chain, &chain.last_broadcast()));
        last.push(txid);
        // Confirmed coins only: the next payment does not build on this one's change.
        wallet.clone().sync().await.unwrap();
    }
    for txid in &last {
        chain.drop_tx(*txid);
    }
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        stored_rows(&wallet),
        "dropped:rbf:1,dropped:rbf:1,dropped:rbf:1"
    );
    assert_eq!(retired_rows(&wallet), 18);

    // A new payment to the address spends a coin of each payment. A node can hold one
    // version of each, so it asks for the best of each together.
    let together: u64 = best.iter().sum();
    let min = min_rate(
        wallet
            .clone()
            .calculate_total_fee(recipient(), 40_000, rate(1), None)
            .await
            .unwrap_err(),
    );
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), 40_000, kwu(min), None)
        .await
        .unwrap();
    assert_eq!(prepared.inputs().len(), 3);
    accepted(&prepared.clone().broadcast().await.unwrap());
    let forced = chain.last_broadcast();
    let fee = fee_of(&chain, &forced);
    assert!(fee >= together + vsize(&forced));
    assert!(
        fee <= together + vsize(&forced) + 30,
        "{fee} for {together}"
    );
    assert!(fee <= most_at_rate(&forced, min));

    // That send is lost too. The next one conflicts with it and with one version of each
    // payment: a node holds the send alone or the three, so it asks for the send, which
    // paid more than the three.
    chain.drop_tx(forced.compute_txid());
    wallet.clone().sync().await.unwrap();
    let min = min_rate(
        wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), None)
            .await
            .unwrap_err(),
    );
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, kwu(min), None)
            .await
            .unwrap(),
    );
    let next = chain.last_broadcast();
    let next_fee = fee_of(&chain, &next);
    assert!(next_fee >= fee + vsize(&next));
    // Its size as laid out is a virtual byte or so above the lost send's as signed, and
    // each is paid at that one's rate.
    assert!(next_fee <= fee + vsize(&next) + 45, "{next_fee} for {fee}");
}

#[tokio::test]
async fn a_minimum_above_the_highest_rate_is_a_rate_too_high() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000_000]).await;
    wallet.set_eviction_grace_for_test(0);
    // Sent at almost the highest rate the wallet takes, and lost.
    let max = 1_250_000;
    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 50_000, kwu(max - 100), None)
            .await
            .unwrap(),
    );
    chain.drop_tx(sent);
    wallet.clone().sync().await.unwrap();
    let too_high = OnchainWalletError::FeeRateTooHigh {
        max_sat_per_kwu: max,
    };
    // A replacement would need more than that rate: no call names a rate it would then
    // refuse.
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), kwu(max))
            .await,
        Err(too_high.clone())
    );
    assert_eq!(
        wallet
            .clone()
            .send_to_address(recipient(), 50_000, rate(1), None)
            .await,
        Err(too_high.clone())
    );
    assert_eq!(
        wallet
            .clone()
            .quote_send_all(recipient(), rate(1), None)
            .await,
        Err(too_high)
    );
    // The same transaction again is no replacement.
    resent(
        &wallet
            .clone()
            .rebroadcast_transaction(sent.to_string())
            .await
            .unwrap(),
    );
}

// ── Which coins a payment takes around them ─────────────────────────────

#[tokio::test]
async fn a_payment_to_someone_else_leaves_the_coins_of_a_dropped_payment_alone() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[1_000_000, 300_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(100), None)
            .await
            .unwrap(),
    );
    let dropped = chain.last_broadcast();
    chain.drop_tx(sent);
    wallet.clone().sync().await.unwrap();

    // The larger coin is the dropped payment's. A payment the other coin covers takes
    // that one, at the rate asked for.
    let other = address_of(0x77);
    let quote = wallet
        .clone()
        .calculate_total_fee(other.clone(), 50_000, rate(2), None)
        .await
        .unwrap();
    let prepared = wallet
        .clone()
        .prepare_send_to_address(other.clone(), 50_000, rate(2), None)
        .await
        .unwrap();
    assert!(!shares_a_coin(&prepared, &dropped));
    assert_eq!(prepared.mining_fee_sats(), quote);
    assert!(quote < 400, "{quote}");
    prepared.cancel().await.unwrap();

    // One that needs the larger coin is a replacement of the dropped payment, and says
    // what that takes.
    let min = min_rate(
        wallet
            .clone()
            .calculate_total_fee(other.clone(), 500_000, rate(2), None)
            .await
            .unwrap_err(),
    );
    assert!(min > 25_000, "{min}");
    // Dismissed, the dropped payment is no longer the wallet's concern. A node that
    // kept it has it still, so its coin costs the same.
    wallet
        .clone()
        .dismiss_dropped_broadcast(sent.to_string())
        .await
        .unwrap();
    assert_eq!(
        wallet
            .clone()
            .calculate_total_fee(other.clone(), 500_000, rate(2), None)
            .await,
        Err(OnchainWalletError::ReplacementFeeTooLow {
            min_sat_per_kwu: min
        })
    );
    assert_eq!(
        wallet
            .clone()
            .calculate_total_fee(other.clone(), 50_000, rate(2), None)
            .await,
        Ok(quote)
    );
    let paid = wallet
        .clone()
        .send_to_address(other, 500_000, kwu(min), None)
        .await
        .unwrap();
    accepted(&paid);
    let replacement = chain.last_broadcast();
    assert!(fee_of(&chain, &replacement) >= fee_of(&chain, &dropped) + vsize(&replacement));
    // The coin that brings most pays it alone.
    assert_eq!(replacement.input.len(), 1);
}

#[tokio::test]
async fn a_send_forced_onto_a_dropped_payments_coin_adds_confirmed_coins_only() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 5_000_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let coins = spendable(&wallet).await;
    let small = coins
        .iter()
        .find(|coin| coin.value_sats == 100_000)
        .unwrap();
    let large = coins
        .iter()
        .find(|coin| coin.value_sats == 5_000_000)
        .unwrap();
    // The payment that will be dropped, from the small coin.
    let dropped = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), Some(vec![outpoint(small)]))
            .await
            .unwrap(),
    );
    let dropped_tx = chain.last_broadcast();
    // Another payment from the large coin: its change is unconfirmed.
    let other = accepted(
        &wallet
            .clone()
            .send_to_address(
                address_of(0x66),
                1_000_000,
                rate(1),
                Some(vec![outpoint(large)]),
            )
            .await
            .unwrap(),
    );
    chain.drop_tx(dropped);
    wallet.clone().sync().await.unwrap();
    assert_eq!(rows(&wallet), "accepted:send:1,dropped:send:1");

    // A new payment to the address replaces the dropped one, and nodes do not let a
    // replacement add an unconfirmed coin. The only other coin is unconfirmed change.
    for asked in [rate(1), rate(50)] {
        assert_eq!(
            wallet
                .clone()
                .prepare_send_to_address(recipient(), 500_000, asked, None)
                .await
                .err(),
            Some(OnchainWalletError::InsufficientFunds)
        );
    }
    // A send of everything to the address leaves the change where it is.
    let min = min_rate(
        wallet
            .clone()
            .quote_send_all(recipient(), rate(1), None)
            .await
            .unwrap_err(),
    );
    let all = wallet
        .clone()
        .quote_send_all(recipient(), kwu(min), None)
        .await
        .unwrap();
    assert_eq!(all.left_out_inputs, 1);
    assert!(all.recipient_amount_sats < 100_000);

    // Once the change is confirmed it is added.
    chain.confirm(other);
    wallet.clone().sync().await.unwrap();
    let prepared = at_the_rate_named(rate(1), |rate| {
        wallet
            .clone()
            .prepare_send_to_address(recipient(), 500_000, rate, None)
    })
    .await
    .unwrap();
    assert_eq!(prepared.inputs().len(), 2);
    assert!(shares_a_coin(&prepared, &dropped_tx));
    prepared.cancel().await.unwrap();
}

fn rows(wallet: &Arc<OnchainWallet>) -> String {
    let rows = stored_rows(wallet);
    let mut rows: Vec<&str> = rows.split(',').collect();
    rows.sort_unstable();
    rows.join(",")
}

// ── Transactions that spend from a rival ────────────────────────────────

#[tokio::test]
async fn a_replacement_pays_for_what_was_spent_from_the_one_it_replaces() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[1_000_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let parent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), None)
            .await
            .unwrap(),
    );
    let parent_tx = chain.last_broadcast();
    let parent_fee = fee_of(&chain, &parent_tx);
    let child = accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(rate(60)), None)
            .await
            .unwrap(),
    );
    let child_tx = chain.last_broadcast();
    assert_eq!(child_tx.compute_txid(), child);
    let child_fee = 1_000_000
        - 40_000
        - parent_fee
        - child_tx
            .output
            .iter()
            .map(|output| output.value.to_sat())
            .sum::<u64>();
    // The server loses both.
    chain.drop_tx(parent);
    wallet.clone().sync().await.unwrap();
    wallet.clone().sync().await.unwrap();
    assert_eq!(rows(&wallet), "dropped:cpfp:1,dropped:send:1");

    // A node that kept them drops the child with the parent, and asks a replacement of
    // the parent for the fees of both. The child's own rate is not one to beat.
    let min = min_rate(
        wallet
            .clone()
            .bump_fee_by_rbf(parent.to_string(), rate(3))
            .await
            .unwrap_err(),
    );
    let child_rate = child_fee * 1000 / child_tx.weight().to_wu();
    assert!(min < child_rate);
    accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(parent.to_string(), kwu(min))
            .await
            .unwrap(),
    );
    let bump = chain.last_broadcast();
    let fee = fee_of(&chain, &bump);
    assert!(fee >= parent_fee + child_fee + vsize(&bump));
    assert!(fee <= most_at_rate(&bump, min));
}

#[tokio::test]
async fn a_second_child_replaces_a_first_one_the_server_lost() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[1_000_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let parent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), None)
            .await
            .unwrap(),
    );
    let first = accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(rate(30)), None)
            .await
            .unwrap(),
    );
    let first_tx = chain.last_broadcast();
    let first_fee = fee_of(&chain, &first_tx);
    chain.drop_tx(first);
    wallet.clone().sync().await.unwrap();
    assert_eq!(rows(&wallet), "accepted:send:1,dropped:cpfp:1");

    // A new child spends the same output of the parent.
    let min = min_rate(
        wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(rate(5)), None)
            .await
            .unwrap_err(),
    );
    assert!(min > 30 * 250 + 150, "{min}");
    accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(kwu(min)), None)
            .await
            .unwrap(),
    );
    let second = chain.last_broadcast();
    assert!(fee_of(&chain, &second) >= first_fee + vsize(&second));
    assert!(fee_of(&chain, &second) <= most_at_rate(&second, min));
}

#[tokio::test]
async fn a_prepared_fee_bump_whose_original_got_a_child_names_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[1_000_000]).await;
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), None)
            .await
            .unwrap(),
    );
    let bump = wallet
        .clone()
        .prepare_bump_fee_by_rbf(original.to_string(), rate(5))
        .await
        .unwrap();
    let child = accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(original.to_string(), Some(rate(10)), None)
            .await
            .unwrap(),
    );
    // The prepared bump and a new one say the same.
    let has_descendant = OnchainWalletError::TransactionHasDescendant {
        descendant_txid: child.to_string(),
    };
    let broadcasts = chain.broadcast_count();
    assert_eq!(bump.clone().broadcast().await, Err(has_descendant.clone()));
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(5))
            .await,
        Err(has_descendant)
    );
    assert_eq!(chain.broadcast_count(), broadcasts);
    assert_eq!(rows(&wallet), "accepted:cpfp:1,accepted:send:1");
}

/// What the store keeps of the transactions that are tracked no more, oldest first.
fn kept(wallet: &Arc<OnchainWallet>) -> String {
    wallet.store_for_test().query_for_test(
        "SELECT COALESCE(group_concat(state || ':' || kind, ','), '')
         FROM (SELECT * FROM broadcasts WHERE state IN ('retired', 'dismissed') ORDER BY rowid)",
    )
}

#[tokio::test]
async fn a_dismissed_transaction_that_lost_to_a_block_is_no_rival_from_that_block_on() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000, 100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let coins = spendable(&wallet).await;
    // A send of everything at 80 sat/vB that the server loses, and the user dismisses.
    let all = accepted(
        &wallet
            .clone()
            .send_all_to_address(address_of(0x51), rate(80), None)
            .await
            .unwrap(),
    );
    wallet.clone().sync().await.unwrap();
    chain.drop_tx(all);
    wallet.clone().sync().await.unwrap();
    wallet
        .clone()
        .dismiss_dropped_broadcast(all.to_string())
        .await
        .unwrap();
    assert_eq!(kept(&wallet), "dismissed:send_all");

    // While it can confirm, a payment from one of its coins has to beat it.
    let second = Some(vec![outpoint(&coins[1])]);
    let quote = |coin: Option<Vec<OnchainOutPoint>>| {
        wallet
            .clone()
            .calculate_total_fee(address_of(0x53), 10_000, rate(1), coin)
    };
    assert!(min_rate(quote(second.clone()).await.unwrap_err()) > 20_000);

    // A payment from the first coin replaces it and confirms: it can confirm no more.
    let first = Some(vec![outpoint(&coins[0])]);
    let min = min_rate(quote(first.clone()).await.unwrap_err());
    let paid = accepted(
        &wallet
            .clone()
            .send_to_address(address_of(0x52), 10_000, kwu(min), first)
            .await
            .unwrap(),
    );
    chain.confirm(paid);
    wallet.clone().sync().await.unwrap();
    // The row is kept while the block can be undone, and from the first block on the
    // other two coins are spent at the rate asked for.
    for _ in 0..3 {
        assert_eq!(kept(&wallet), "dismissed:send_all");
        let fee = quote(second.clone()).await.unwrap();
        assert!(fee < 200, "{fee}");
        let everything = wallet
            .clone()
            .quote_send_all(address_of(0x54), rate(1), None)
            .await
            .unwrap();
        assert!(everything.fee_sats < 400, "{everything:?}");
        chain.mine();
        wallet.clone().sync().await.unwrap();
    }
}

#[tokio::test]
async fn a_retired_fee_bump_that_lost_to_a_block_is_no_rival_from_that_block_on() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[50_000, 400_000, 300_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let coins = spendable(&wallet).await;
    let of = |sats: u64| -> Vec<OnchainOutPoint> {
        coins
            .iter()
            .filter(|coin| coin.value_sats == sats)
            .map(outpoint)
            .collect()
    };
    // A payment that leaves little change, so that a fee bump has to add a coin.
    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(address_of(0x61), 49_000, rate(1), Some(of(50_000)))
            .await
            .unwrap(),
    );
    let original = chain.last_broadcast();
    wallet.clone().sync().await.unwrap();
    // The fee bump at 60 sat/vB adds the largest coin.
    let bump = accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), rate(60))
            .await
            .unwrap(),
    );
    let bump_tx = chain.last_broadcast();
    assert_eq!(bump_tx.input.len(), 2);
    let added = bump_tx
        .input
        .iter()
        .map(|input| input.previous_output)
        .find(|outpoint| !inputs(&original).contains(outpoint))
        .unwrap();
    assert_eq!(named(&[added]), Some(of(400_000)));
    wallet.clone().sync().await.unwrap();
    // A second bump takes its place on the server, so the first is tracked no more.
    let second = accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(bump.to_string(), rate(80))
            .await
            .unwrap(),
    );
    wallet.clone().sync().await.unwrap();
    assert_eq!(kept(&wallet), "retired:send,retired:rbf");
    // The server loses the second, and a node that kept the original relays it back.
    chain.drop_tx(second);
    assert!(chain.relay(&original));
    wallet.clone().sync().await.unwrap();
    wallet.clone().sync().await.unwrap();

    // While the bumps can confirm, a payment from the coin they added has to beat them.
    let quote = || {
        wallet
            .clone()
            .calculate_total_fee(address_of(0x62), 350_000, rate(1), Some(of(400_000)))
    };
    assert!(min_rate(quote().await.unwrap_err()) > 15_000);

    // The original confirms: neither bump can confirm any more, and the row of the first
    // is kept while the block can be undone.
    chain.confirm(sent);
    wallet.clone().sync().await.unwrap();
    for _ in 0..3 {
        assert!(kept(&wallet).contains("retired:rbf"), "{}", kept(&wallet));
        let fee = quote().await.unwrap();
        assert!(fee < 200, "{fee}");
        let everything = wallet
            .clone()
            .quote_send_all(address_of(0x63), rate(1), None)
            .await
            .unwrap();
        assert!(everything.fee_sats < 300, "{everything:?}");
        chain.mine();
        wallet.clone().sync().await.unwrap();
    }
}

/// A payment at 1 sat/vB from `coins` and a child at `child_rate`, both lost by the
/// server and dropped by the wallet. Returns the two transactions with their fees.
async fn a_lost_parent_and_child(
    wallet: &Arc<OnchainWallet>,
    chain: &FakeChain,
    amount: u64,
    child_rate: OnchainFeeRate,
) -> ((Transaction, u64), (Transaction, u64)) {
    wallet.set_eviction_grace_for_test(0);
    let parent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), amount, rate(1), None)
            .await
            .unwrap(),
    );
    let parent_tx = chain.last_broadcast();
    accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(child_rate), None)
            .await
            .unwrap(),
    );
    let child_tx = chain.last_broadcast();
    wallet.clone().sync().await.unwrap();
    chain.drop_tx(parent);
    wallet.clone().sync().await.unwrap();
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(wallet), "dropped:send:1,dropped:cpfp:1");
    let fees = (fee_of(chain, &parent_tx), fee_of(chain, &child_tx));
    ((parent_tx, fees.0), (child_tx, fees.1))
}

#[tokio::test]
async fn a_lost_parent_is_replaced_at_the_rate_it_reached_with_its_child() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[10_000_000]).await;
    let ((parent, parent_fee), (child, child_fee)) =
        a_lost_parent_and_child(&wallet, &chain, 50_000, rate(100)).await;
    let txid = parent.compute_txid().to_string();
    let child_rate = child_fee * 1000 / child.weight().to_wu();
    let package =
        (parent_fee + child_fee) * 1000 / (parent.weight().to_wu() + child.weight().to_wu());
    assert!(child_rate > 2 * package);

    // The replacement pushes out both, so it pays for both and for its own relay. That
    // is more than the rate the two reached together asks, and it is all a node asks:
    // the child's own rate, which is higher, is not a rate to beat.
    let min = min_rate(
        wallet
            .clone()
            .bump_fee_by_rbf(txid.clone(), rate(3))
            .await
            .unwrap_err(),
    );
    assert!(min < child_rate, "{min} against the child's {child_rate}");
    let prepared = wallet
        .clone()
        .prepare_bump_fee_by_rbf(txid.clone(), kwu(min))
        .await
        .unwrap();
    let needed = parent_fee + child_fee + prepared.weight_units().div_ceil(4);
    assert!(prepared.mining_fee_sats() >= needed);
    assert!(
        prepared.mining_fee_sats() <= needed + 1,
        "{} for {needed}",
        prepared.mining_fee_sats()
    );
    prepared.cancel().await.unwrap();
    // One below is refused with the same rate.
    assert_eq!(
        min_rate(
            wallet
                .clone()
                .bump_fee_by_rbf(txid, kwu(min - 1))
                .await
                .unwrap_err()
        ),
        min
    );
}

#[tokio::test]
async fn a_heavy_lost_parent_is_not_asked_for_the_rate_of_the_child_that_lifted_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000u64; 20]).await;
    wallet.set_eviction_grace_for_test(0);
    // A payment from all twenty coins at 1 sat/vB, and the child the wallet proposes
    // for the two to reach 20 sat/vB together.
    let parent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 1_900_000, rate(1), None)
            .await
            .unwrap(),
    );
    let parent_tx = chain.last_broadcast();
    let child_rate = wallet
        .clone()
        .calculate_cpfp_fee_rate_for_target(parent.to_string(), rate(20), None)
        .await
        .unwrap();
    assert!(child_rate.sat_per_kwu > 60_000);
    accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(child_rate), None)
            .await
            .unwrap(),
    );
    let child_tx = chain.last_broadcast();
    let both = fee_of(&chain, &parent_tx) + fee_of(&chain, &child_tx);
    wallet.clone().sync().await.unwrap();
    chain.drop_tx(parent);
    wallet.clone().sync().await.unwrap();
    wallet.clone().sync().await.unwrap();

    // The two reached 20 sat/vB. At 25 a transaction as heavy as the parent is made: a
    // fee bump of it, and a send of everything.
    let bump = wallet
        .clone()
        .prepare_bump_fee_by_rbf(parent.to_string(), rate(25))
        .await
        .unwrap();
    assert!(bump.mining_fee_sats() >= both + bump.weight_units().div_ceil(4));
    bump.cancel().await.unwrap();
    let everything = wallet
        .clone()
        .quote_send_all(address_of(0x77), rate(25), None)
        .await
        .unwrap();
    assert!(everything.fee_sats >= both);
    assert_eq!(everything.left_out_inputs, 0);
    // A payment that needs half the coins is lighter, and pays the fees of the two at a
    // higher rate, which is still far below the child's.
    let pay = |rate: OnchainFeeRate| {
        wallet
            .clone()
            .calculate_total_fee(recipient(), 1_000_000, rate, None)
    };
    let min = min_rate(pay(rate(25)).await.unwrap_err());
    assert!(min < 12_000, "{min}");
    let fee = pay(kwu(min)).await.unwrap();
    assert!((both..both + 1_000).contains(&fee), "{fee} for {both}");
    // At 20 it is refused: it has to pay for its own relay on top of the two.
    let min = min_rate(
        wallet
            .clone()
            .quote_send_all(address_of(0x77), rate(20), None)
            .await
            .unwrap_err(),
    );
    assert!((5_250..6_000).contains(&min), "{min}");
}

#[tokio::test]
async fn lost_versions_of_a_child_count_once_for_the_replacement_of_their_parent() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[10_000_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let parent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 50_000, rate(1), None)
            .await
            .unwrap(),
    );
    let parent_fee = fee_of(&chain, &chain.last_broadcast());
    // A child at 10 sat/vB, bumped four times up to 50.
    let mut child = accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(rate(10)), None)
            .await
            .unwrap(),
    );
    let mut fees = vec![fee_of(&chain, &chain.last_broadcast())];
    for step in 1..=4u64 {
        child = accepted(
            &wallet
                .clone()
                .bump_fee_by_rbf(child.to_string(), rate(10 + 10 * step))
                .await
                .unwrap(),
        );
        fees.push(fee_of(&chain, &chain.last_broadcast()));
    }
    wallet.clone().sync().await.unwrap();
    chain.drop_tx(parent);
    wallet.clone().sync().await.unwrap();
    wallet.clone().sync().await.unwrap();

    // A node holds one version of the child. The replacement of the parent pays for the
    // parent, the best paid version and its own relay.
    let best = *fees.iter().max().unwrap();
    assert!(fees.iter().sum::<u64>() > 2 * best);
    let min = min_rate(
        wallet
            .clone()
            .bump_fee_by_rbf(parent.to_string(), rate(3))
            .await
            .unwrap_err(),
    );
    let prepared = wallet
        .clone()
        .prepare_bump_fee_by_rbf(parent.to_string(), kwu(min))
        .await
        .unwrap();
    let needed = parent_fee + best + prepared.weight_units().div_ceil(4);
    assert!(prepared.mining_fee_sats() >= needed);
    assert!(
        prepared.mining_fee_sats() <= needed + 1,
        "{} for {needed}",
        prepared.mining_fee_sats()
    );
    prepared.cancel().await.unwrap();
}

/// A wallet with a small coin that a lost send at 40 sat/vB spent, and the other coins
/// untouched. Returns the small coin.
async fn with_a_small_coin_under_an_expensive_send(
    dir: &std::path::Path,
    chain: &Arc<FakeChain>,
    others: &[u64],
) -> (Arc<OnchainWallet>, OnchainOutPoint) {
    let mut coins = vec![5_000];
    coins.extend_from_slice(others);
    let wallet = funded(dir, chain, &coins).await;
    wallet.set_eviction_grace_for_test(0);
    let small = spendable(&wallet)
        .await
        .iter()
        .find(|coin| coin.value_sats == 5_000)
        .map(outpoint)
        .unwrap();
    let lost = accepted(
        &wallet
            .clone()
            .send_all_to_address(address_of(0x41), rate(40), Some(vec![small.clone()]))
            .await
            .unwrap(),
    );
    assert!(fee_of(chain, &chain.last_broadcast()) > 4_000);
    wallet.clone().sync().await.unwrap();
    chain.drop_tx(lost);
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "dropped:send_all:1");
    (wallet, small)
}

#[tokio::test]
async fn a_send_of_everything_leaves_a_coin_whose_rival_costs_more_than_it_brings() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, small) =
        with_a_small_coin_under_an_expensive_send(dir.path(), &chain, &[1_000_000, 300_000]).await;

    // With the small coin every node that kept the lost send would ask for more than
    // 4,000 sats, at 41 sat/vB for the whole transaction. The coin holds 5,000. It is
    // left where it is, as a coin is that holds less than its own input costs, and the
    // rest goes out at the rate asked for.
    let quote = wallet
        .clone()
        .quote_send_all(address_of(0x42), rate(1), None)
        .await
        .unwrap();
    assert_eq!(quote.left_out_inputs, 1);
    assert_eq!(quote.left_out_sats, 5_000);
    assert!(quote.fee_sats < 200, "{quote:?}");
    assert_eq!(quote.recipient_amount_sats, 1_300_000 - quote.fee_sats);
    let prepared = wallet
        .clone()
        .prepare_send_all_to_address(address_of(0x42), rate(1), None)
        .await
        .unwrap();
    assert_eq!(prepared.inputs().len(), 2);
    assert!(!prepared.inputs().contains(&small));
    assert_eq!(prepared.left_out_inputs(), 1);
    prepared.cancel().await.unwrap();

    // Named alone it is the transaction's only coin: it brings what the rival leaves of
    // it, and the call says what that takes.
    let min = min_rate(
        wallet
            .clone()
            .quote_send_all(address_of(0x42), rate(1), Some(vec![small.clone()]))
            .await
            .unwrap_err(),
    );
    assert!(min > 10_000, "{min}");
    // Named with a large coin it is left out again, and counted.
    let large = spendable(&wallet)
        .await
        .iter()
        .find(|coin| coin.value_sats == 1_000_000)
        .map(outpoint)
        .unwrap();
    let quote = wallet
        .clone()
        .quote_send_all(address_of(0x42), rate(1), Some(vec![small, large]))
        .await
        .unwrap();
    assert_eq!((quote.left_out_inputs, quote.left_out_sats), (1, 5_000));
}

#[tokio::test]
async fn a_send_of_everything_takes_a_coin_that_brings_more_than_its_rival_costs() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[400_000, 300_000, 5_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let coins = spendable(&wallet).await;
    let of = |sats: u64| {
        coins
            .iter()
            .find(|coin| coin.value_sats == sats)
            .map(outpoint)
    };
    // A lost send at 10 sat/vB spent the small coin and a large one: the two are judged
    // together, and together they bring far more than the lost send's fee.
    let lost = accepted(
        &wallet
            .clone()
            .send_all_to_address(
                address_of(0x41),
                rate(10),
                Some(vec![of(5_000).unwrap(), of(300_000).unwrap()]),
            )
            .await
            .unwrap(),
    );
    let lost_fee = fee_of(&chain, &chain.last_broadcast());
    wallet.clone().sync().await.unwrap();
    chain.drop_tx(lost);
    wallet.clone().sync().await.unwrap();

    let min = min_rate(
        wallet
            .clone()
            .quote_send_all(address_of(0x42), rate(1), None)
            .await
            .unwrap_err(),
    );
    let quote = wallet
        .clone()
        .quote_send_all(address_of(0x42), kwu(min), None)
        .await
        .unwrap();
    assert_eq!(quote.left_out_inputs, 0);
    // One coin more than the lost send had, at 1 sat/vB above its rate.
    assert!(quote.fee_sats > lost_fee);
    assert!(quote.fee_sats < 2 * lost_fee, "{quote:?} for {lost_fee}");
}

#[tokio::test]
async fn a_payment_does_not_reach_for_a_coin_whose_rival_costs_more_than_it_brings() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, small) =
        with_a_small_coin_under_an_expensive_send(dir.path(), &chain, &[100_000]).await;

    // The other coin does not pay 101,000. The small one would make the payment a
    // replacement at 41 sat/vB and bring nothing at that rate: the funds are short, and
    // no rate is named that would not help.
    let pay = |amount: u64, coins: Option<Vec<OnchainOutPoint>>| {
        wallet
            .clone()
            .calculate_total_fee(address_of(0x43), amount, rate(1), coins)
    };
    assert_eq!(
        wallet
            .clone()
            .prepare_send_to_address(address_of(0x43), 101_000, rate(1), None)
            .await
            .err(),
        Some(OnchainWalletError::InsufficientFunds)
    );
    assert_eq!(
        wallet
            .clone()
            .send_to_address(address_of(0x43), 101_000, rate(1), None)
            .await,
        Err(OnchainWalletError::InsufficientFunds)
    );
    // What the other coin pays goes out at the rate asked for.
    assert!(pay(90_000, None).await.unwrap() < 200);
    // Named, the small coin is spent as named: a replacement, at the rate that takes.
    let min = min_rate(pay(500, Some(vec![small.clone()])).await.unwrap_err());
    let prepared = wallet
        .clone()
        .prepare_send_to_address(address_of(0x43), 500, kwu(min), Some(vec![small.clone()]))
        .await
        .unwrap();
    assert_eq!(prepared.inputs(), vec![small]);
    assert!(prepared.mining_fee_sats() > 4_000);
    prepared.cancel().await.unwrap();
}

#[tokio::test]
async fn a_payment_adds_a_coin_when_its_coins_cannot_pay_what_their_rival_asks() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[8_000, 4_000]).await;
    wallet.set_eviction_grace_for_test(0);
    // A send of everything at 19 sat/vB that the server loses.
    let lost = accepted(
        &wallet
            .clone()
            .send_all_to_address(recipient(), rate(19), None)
            .await
            .unwrap(),
    );
    let lost_tx = chain.last_broadcast();
    let lost_fee = fee_of(&chain, &lost_tx);
    assert!((3_200..3_500).contains(&lost_fee), "{lost_fee}");
    wallet.clone().sync().await.unwrap();
    chain.drop_tx(lost);
    wallet.clone().sync().await.unwrap();

    // A payment of 4,800 to the same address has to spend a coin of it. The larger coin
    // holds the amount, and not the amount with the lost send's fee on top: at no rate
    // does it pay both. With the second coin the payment is made at 1 sat/vB above the
    // lost send's 19, where the larger coin alone would have named 31 and then failed.
    let min = min_rate(
        wallet
            .clone()
            .calculate_total_fee(recipient(), 4_800, rate(1), None)
            .await
            .unwrap_err(),
    );
    assert!(min < 5_200, "{min}");
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), 4_800, kwu(min), None)
        .await
        .unwrap();
    assert_eq!(prepared.inputs().len(), 2);
    let vsize = prepared.weight_units().div_ceil(4);
    let lost_vsize = lost_tx.weight().to_wu().div_ceil(4);
    let needed = (lost_fee + vsize).max((lost_fee * 1000 / lost_vsize + 1000) * vsize / 1000);
    // The fee is worked out with signatures at their largest, a virtual byte more than
    // the signed transaction has.
    let per_vbyte = lost_fee / lost_vsize + 2;
    assert!(
        (needed..=needed + per_vbyte + 2).contains(&prepared.mining_fee_sats()),
        "{} for {needed}",
        prepared.mining_fee_sats(),
    );
    prepared.cancel().await.unwrap();
    // One below is refused for the same rate.
    assert_eq!(
        min_rate(
            wallet
                .clone()
                .calculate_total_fee(recipient(), 4_800, kwu(min - 1), None)
                .await
                .unwrap_err()
        ),
        min
    );
}

#[tokio::test]
async fn a_payment_no_rate_makes_fails_for_its_funds_and_names_no_rate() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[8_000, 4_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let lost = accepted(
        &wallet
            .clone()
            .send_all_to_address(recipient(), rate(19), None)
            .await
            .unwrap(),
    );
    wallet.clone().sync().await.unwrap();
    chain.drop_tx(lost);
    wallet.clone().sync().await.unwrap();

    // 9,000 of the 12,000 at 1 sat/vB is short of the lost send's fee, and at the rate
    // that pays it the coins no longer hold the amount. Naming that rate would send the
    // app to ask again for nothing.
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), 9_000, rate(1), None)
        .await;
    assert_eq!(prepared.err(), Some(OnchainWalletError::InsufficientFunds));
    assert_eq!(
        wallet
            .clone()
            .send_to_address(recipient(), 9_000, rate(1), None)
            .await,
        Err(OnchainWalletError::InsufficientFunds)
    );
    // An amount the coins hold with that fee is named its rate.
    let min = min_rate(
        wallet
            .clone()
            .calculate_total_fee(recipient(), 7_000, rate(1), None)
            .await
            .unwrap_err(),
    );
    wallet
        .clone()
        .calculate_total_fee(recipient(), 7_000, kwu(min), None)
        .await
        .unwrap();
}

/// A wallet with a confirmed coin of 200,000 and the unconfirmed change of a payment a
/// server has. Returns the wallet, the change and the confirmed coin.
async fn with_change_and_a_confirmed_coin(
    dir: &std::path::Path,
    chain: &Arc<FakeChain>,
) -> (Arc<OnchainWallet>, OnchainOutPoint, OnchainOutPoint) {
    let wallet = funded(dir, chain, &[1_000_000, 200_000]).await;
    wallet.set_eviction_grace_for_test(0);
    accepted(
        &wallet
            .clone()
            .send_to_address(address_of(0x41), 100_000, rate(2), None)
            .await
            .unwrap(),
    );
    wallet.clone().sync().await.unwrap();
    let coins = spendable(&wallet).await;
    assert_eq!(coins.len(), 2);
    let change = coins.iter().find(|coin| !coin.is_confirmed).map(outpoint);
    let confirmed = coins.iter().find(|coin| coin.is_confirmed).map(outpoint);
    (wallet, change.unwrap(), confirmed.unwrap())
}

/// Sends everything of `coins` to `address`, at the rate the call names when the one
/// asked for is too low, and has the server lose it.
async fn lose_a_send_of(
    wallet: &Arc<OnchainWallet>,
    chain: &Arc<FakeChain>,
    address: String,
    coins: &[&OnchainOutPoint],
) {
    let coins: Vec<OnchainOutPoint> = coins.iter().map(|coin| (*coin).clone()).collect();
    let send = |at: OnchainFeeRate| {
        wallet
            .clone()
            .send_all_to_address(address.clone(), at, Some(coins.clone()))
    };
    let sent = match send(rate(1)).await {
        Err(OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu }) => {
            send(kwu(min_sat_per_kwu)).await
        }
        other => other,
    };
    let sent = accepted(&sent.unwrap());
    wallet.clone().sync().await.unwrap();
    chain.drop_tx(sent);
    wallet.clone().sync().await.unwrap();
}

#[tokio::test]
async fn unconfirmed_change_a_lost_payment_spent_pays_someone_else() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[1_000_000]).await;
    wallet.set_eviction_grace_for_test(0);
    accepted(
        &wallet
            .clone()
            .send_to_address(address_of(0x41), 100_000, rate(2), None)
            .await
            .unwrap(),
    );
    wallet.clone().sync().await.unwrap();
    // A second payment from the change, which the server loses.
    let second = accepted(
        &wallet
            .clone()
            .send_to_address(address_of(0x42), 50_000, rate(2), None)
            .await
            .unwrap(),
    );
    wallet.clone().sync().await.unwrap();
    chain.drop_tx(second);
    wallet.clone().sync().await.unwrap();
    let coins = spendable(&wallet).await;
    assert_eq!(coins.len(), 1);
    assert!(!coins[0].is_confirmed);

    // The change is the wallet's whole balance. A payment to someone else replaces the
    // lost one for a node that kept it, and the change is no unconfirmed coin it adds:
    // the lost payment spent it.
    let min = min_rate(
        wallet
            .clone()
            .calculate_total_fee(address_of(0x43), 30_000, rate(2), None)
            .await
            .unwrap_err(),
    );
    assert_one_sat_per_vbyte_above(min, 500);
    let prepared = wallet
        .clone()
        .prepare_send_to_address(address_of(0x43), 30_000, kwu(min), None)
        .await
        .unwrap();
    assert_eq!(prepared.inputs(), vec![outpoint(&coins[0])]);
    accepted(&prepared.broadcast().await.unwrap());
}

#[tokio::test]
async fn unconfirmed_change_is_not_added_beside_a_rival_that_did_not_spend_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, change, confirmed) = with_change_and_a_confirmed_coin(dir.path(), &chain).await;
    // Two lost sends, one on each coin.
    lose_a_send_of(&wallet, &chain, address_of(0x44), &[&confirmed]).await;
    lose_a_send_of(&wallet, &chain, address_of(0x42), &[&change]).await;
    assert_eq!(spendable(&wallet).await.len(), 2);

    // A payment that needs both coins would replace both sends. A node that kept only
    // the one on the confirmed coin sees the change as an unconfirmed coin the
    // replacement adds, and refuses it: the two are not spent together.
    assert_eq!(
        wallet
            .clone()
            .prepare_send_to_address(address_of(0x43), 1_000_000, rate(5), None)
            .await
            .err(),
        Some(OnchainWalletError::InsufficientFunds)
    );
    // The quote says the same: a send of everything delivers more than the amount, and
    // its fee is not the fee of this payment.
    let all = wallet
        .clone()
        .quote_send_all(address_of(0x43), rate(5), None)
        .await
        .unwrap();
    assert!(all.recipient_amount_sats > 1_000_000);
    assert_eq!(
        wallet
            .clone()
            .calculate_total_fee(address_of(0x43), 1_000_000, rate(5), None)
            .await,
        Err(OnchainWalletError::InsufficientFunds)
    );
    // An amount above what a send of everything delivers costs what that costs.
    assert_eq!(
        wallet
            .clone()
            .calculate_total_fee(
                address_of(0x43),
                all.recipient_amount_sats + 1,
                rate(5),
                None
            )
            .await,
        Ok(all.fee_sats)
    );
    // An amount the change pays is paid from it alone.
    let prepared = wallet
        .clone()
        .prepare_send_to_address(address_of(0x43), 500_000, rate(5), None)
        .await
        .unwrap();
    assert_eq!(prepared.inputs(), vec![change.clone()]);
    prepared.cancel().await.unwrap();
    // Named, they are spent as named.
    let prepared = wallet
        .clone()
        .prepare_send_to_address(
            address_of(0x43),
            1_000_000,
            rate(5),
            Some(vec![change, confirmed]),
        )
        .await
        .unwrap();
    prepared.cancel().await.unwrap();
}

#[tokio::test]
async fn unconfirmed_change_is_added_when_every_rival_on_the_coins_spent_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, change, confirmed) = with_change_and_a_confirmed_coin(dir.path(), &chain).await;
    // A lost send of the change, and a lost send of both coins.
    lose_a_send_of(&wallet, &chain, address_of(0x42), &[&change]).await;
    lose_a_send_of(&wallet, &chain, address_of(0x45), &[&change, &confirmed]).await;
    assert_eq!(spendable(&wallet).await.len(), 2);

    // Whichever of the two a node kept spent the change: a payment from both coins
    // adds no unconfirmed coin to either.
    let pay = |at: OnchainFeeRate| {
        wallet
            .clone()
            .prepare_send_to_address(address_of(0x43), 1_000_000, at, None)
    };
    let min = min_rate(pay(rate(1)).await.err().unwrap());
    let prepared = pay(kwu(min)).await.unwrap();
    let mut inputs = prepared.inputs();
    inputs.sort_by_key(|coin| (coin.txid.clone(), coin.vout));
    let mut both = vec![change.clone(), confirmed.clone()];
    both.sort_by_key(|coin| (coin.txid.clone(), coin.vout));
    assert_eq!(inputs, both);
    prepared.cancel().await.unwrap();

    // A third lost send, of the confirmed coin alone, did not spend it.
    lose_a_send_of(&wallet, &chain, address_of(0x46), &[&confirmed]).await;
    assert_eq!(
        pay(rate(1)).await.err(),
        Some(OnchainWalletError::InsufficientFunds)
    );
}

/// A fee bump of a transaction the store has no row of, one another install of the
/// wallet sent, still replaces it: it pays that transaction's fee and its own relay.
#[tokio::test]
async fn a_fee_bump_of_a_transaction_without_a_row_pays_what_a_node_asks() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[200_000]).await;
    let sent = wallet
        .clone()
        .send_to_address(recipient(), 50_000, rate(10), None)
        .await
        .unwrap();
    let OnchainSendResult::Accepted {
        fee_sats: original_fee,
        ..
    } = sent
    else {
        panic!("{sent:?}");
    };
    let original = txid(&sent);
    // The same wallet on another phone, from the seed.
    let other_dir = tempfile::tempdir().unwrap();
    let other = open(other_dir.path(), &chain);
    other.clone().full_scan(None).await.unwrap();
    assert!(pending(&other).await.is_empty());
    // A hair above the original's rate pays less than its fee and the relay of the new
    // one: the wallet names the rate that does.
    let asked = OnchainFeeRate {
        sat_per_kwu: rate(10).sat_per_kwu + 1,
    };
    let named = named_rate(
        other
            .clone()
            .bump_fee_by_rbf(original.to_string(), asked)
            .await,
    );
    assert!(named > asked.sat_per_kwu);
    let bumped = other
        .clone()
        .bump_fee_by_rbf(original.to_string(), OnchainFeeRate { sat_per_kwu: named })
        .await
        .unwrap();
    let bump = chain.last_broadcast();
    assert_eq!(bump.compute_txid(), accepted(&bumped));
    assert!(fee_of(&chain, &bump) >= original_fee + bump.vsize() as u64);
}
