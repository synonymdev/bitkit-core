//! How transactions are built: which coins a payment takes, what a fee bump and a child
//! pay, and how long it takes in a large wallet.

use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bitcoin::hashes::Hash;
use bitcoin::{OutPoint, Transaction, Txid};

use super::super::errors::OnchainWalletError;
use super::super::types::*;
use super::super::wallet::send_for_test::{left_to_lift, Ancestor};
use super::super::wallet::OnchainWallet;
use super::send::*;
use super::support::*;

fn kwu(sat_per_kwu: u64) -> OnchainFeeRate {
    OnchainFeeRate { sat_per_kwu }
}

fn note(line: String) {
    writeln!(std::io::stderr(), "{line}").unwrap();
}

/// How long reads and builds take as the number of coins grows. Run in release:
/// `cargo test --release --lib building_by_wallet_size -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "a measurement, run in release"]
async fn building_by_wallet_size_is_quick() {
    let mut slowest = Duration::ZERO;
    for (coins, separate) in [
        (100usize, true),
        (200, true),
        (400, true),
        (800, true),
        (1_500, true),
        (800, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = open(dir.path(), &chain);
        let address = wallet.clone().new_address().await.unwrap();
        if separate {
            for _ in 0..coins {
                chain.receive_confirmed(&address, 2_000);
            }
            chain.receive_confirmed(&address, 100_000_000);
        } else {
            let mut outputs = vec![2_000u64; coins];
            outputs.push(100_000_000);
            let txid = chain.receive_outputs(&address, &outputs);
            chain.confirm(txid);
        }
        wallet.clone().sync().await.unwrap();

        let started = Instant::now();
        let quote_all = wallet
            .clone()
            .quote_send_all(recipient(), kwu(250), None)
            .await
            .map(|quote| quote.fee_sats);
        let quote_all_time = started.elapsed();

        let started = Instant::now();
        let quote = wallet
            .clone()
            .calculate_total_fee(recipient(), 50_000_000, kwu(250), None)
            .await
            .unwrap();
        let quote_time = started.elapsed();

        let started = Instant::now();
        let prepared = wallet
            .clone()
            .prepare_send_to_address(recipient(), 50_000_000, kwu(250), None)
            .await
            .unwrap();
        let prepare_time = started.elapsed();
        let prepared_inputs = prepared.inputs().len();
        prepared.cancel().await.unwrap();

        let started = Instant::now();
        let selected = wallet
            .clone()
            .select_utxos_with_algorithm(
                50_000_000,
                kwu(250),
                OnchainCoinSelectionAlgorithm::LargestFirst,
                None,
            )
            .await
            .unwrap();
        let select_time = started.elapsed();

        // A payment the large coin does not cover alone takes many inputs to sign.
        let started = Instant::now();
        let many = wallet
            .clone()
            .prepare_send_to_address(recipient(), 100_000_000 + 300 * 1_500, kwu(250), None)
            .await;
        let many_time = started.elapsed();
        let many_inputs = match many {
            Ok(many) => {
                let inputs = many.inputs().len();
                many.cancel().await.unwrap();
                inputs.to_string()
            }
            Err(error) => format!("{error:?}"),
        };

        let started = Instant::now();
        let all = wallet
            .clone()
            .prepare_send_all_to_address(recipient(), kwu(250), None)
            .await;
        let all_time = started.elapsed();
        let all_inputs = match all {
            Ok(all) => {
                let inputs = all.inputs().len();
                all.cancel().await.unwrap();
                inputs.to_string()
            }
            Err(error) => format!("{error:?}"),
        };

        note(format!(
            "TIMING coins={coins} separate={separate}: quote_send_all {quote_all_time:?} ({quote_all:?}) | \
             calculate_total_fee {quote_time:?} (fee {quote}) | prepare_send {prepare_time:?} \
             ({prepared_inputs} inputs) | select largest first {select_time:?} ({} coins) | \
             prepare_send of many {many_time:?} ({many_inputs} inputs) | prepare_send_all \
             {all_time:?} ({all_inputs} inputs)",
            selected.len(),
        ));
        if coins == 1_500 {
            slowest = quote_time.max(prepare_time);
        }
    }
    assert!(slowest < Duration::from_secs(1), "{slowest:?}");
}

fn kwu_paid(chain: &FakeChain, txs: &[&Transaction]) -> u64 {
    let fee: u64 = txs.iter().map(|tx| fee_of(chain, tx)).sum();
    let weight: u64 = txs.iter().map(|tx| tx.weight().to_wu()).sum();
    fee * 1000 / weight
}

// ── Which coins an automatic payment takes ──────────────────────────────

#[tokio::test]
async fn an_automatic_payment_costs_what_its_cheapest_coins_cost() {
    // Many small coins and one that covers the payment. Drawn at random, the payment took
    // up to 148 inputs and paid up to 70 times the fee.
    for (small, value, sat_per_vb) in [(60usize, 20_000u64, 50u64), (150, 5_000, 10)] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = open(dir.path(), &chain);
        let address = wallet.clone().new_address().await.unwrap();
        let mut outputs = vec![value; small];
        outputs.push(100_000_000);
        let funding = chain.receive_outputs(&address, &outputs);
        chain.confirm(funding);
        wallet.clone().sync().await.unwrap();
        let large: Vec<OnchainOutPoint> = spendable(&wallet)
            .await
            .iter()
            .filter(|coin| coin.value_sats == 100_000_000)
            .map(outpoint)
            .collect();
        let from_the_large_coin = wallet
            .clone()
            .calculate_total_fee(
                recipient(),
                50_000_000,
                rate(sat_per_vb),
                Some(large.clone()),
            )
            .await
            .unwrap();
        let quote = wallet
            .clone()
            .calculate_total_fee(recipient(), 50_000_000, rate(sat_per_vb), None)
            .await
            .unwrap();
        assert_eq!(quote, from_the_large_coin);
        // The same request gives the same transaction every time.
        for _ in 0..4 {
            let prepared = wallet
                .clone()
                .prepare_send_to_address(recipient(), 50_000_000, rate(sat_per_vb), None)
                .await
                .unwrap();
            assert_eq!(prepared.inputs(), large);
            assert_eq!(prepared.mining_fee_sats(), quote);
            prepared.cancel().await.unwrap();
        }
        accepted(
            &wallet
                .clone()
                .send_to_address(recipient(), 50_000_000, rate(sat_per_vb), None)
                .await
                .unwrap(),
        );
        assert_eq!(fee_of(&chain, &chain.last_broadcast()), quote);
    }
}

#[tokio::test]
async fn coins_that_pay_exactly_are_taken_when_that_is_cheaper_than_change() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 50_000, 30_000]).await;
    // One input and one output weigh 438 units: at 1,000 sat/kwu the coin of 50,000 pays
    // 49,562 and its own fee to the sat. From the largest coin there would be change, and
    // its output to pay for.
    let quote = wallet
        .clone()
        .calculate_total_fee(recipient(), 49_562, kwu(1_000), None)
        .await
        .unwrap();
    assert_eq!(quote, 438);
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 49_562, kwu(1_000), None)
            .await
            .unwrap(),
    );
    let tx = chain.last_broadcast();
    assert_eq!((tx.input.len(), tx.output.len()), (1, 1));
    assert_eq!(fee_of(&chain, &tx), 438);
    assert_eq!(balance(&wallet).await.total_sats, 130_000);

    // A sat more and no set pays exactly: the largest coin pays, with change.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 50_000, 30_000]).await;
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 49_563, kwu(1_000), None)
            .await
            .unwrap(),
    );
    let tx = chain.last_broadcast();
    assert_eq!((tx.input.len(), tx.output.len()), (1, 2));
    assert_eq!(fee_of(&chain, &tx), 562);

    // Two coins pay 49,290 exactly, for 710 sats. One large coin with change costs 562,
    // and that is what is sent.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 30_000, 20_000]).await;
    let small: Vec<OnchainOutPoint> = spendable(&wallet)
        .await
        .iter()
        .filter(|coin| coin.value_sats < 100_000)
        .map(outpoint)
        .collect();
    assert_eq!(
        wallet
            .clone()
            .calculate_total_fee(recipient(), 49_290, kwu(1_000), Some(small))
            .await,
        Ok(710)
    );
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 49_290, kwu(1_000), None)
            .await
            .unwrap(),
    );
    let tx = chain.last_broadcast();
    assert_eq!((tx.input.len(), tx.output.len()), (1, 2));
    assert_eq!(fee_of(&chain, &tx), 562);
}

#[tokio::test]
async fn the_most_a_wallet_can_send_is_also_what_a_payment_can_pay() {
    // The amounts and rates at which a payment of the maximum was refused.
    for (coins, sat_per_kwu) in [
        (vec![50_000u64], 1_100u64),
        (vec![40_000, 35_000, 25_000], 824),
        (
            vec![
                30_000, 25_000, 20_000, 18_000, 15_000, 12_000, 10_000, 10_000,
            ],
            2_723,
        ),
        (vec![60_000, 600, 700], 2_000),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded(dir.path(), &chain, &coins).await;
        let all = wallet
            .clone()
            .quote_send_all(recipient(), kwu(sat_per_kwu), None)
            .await
            .unwrap();
        let most = all.recipient_amount_sats;
        assert_eq!(
            wallet
                .clone()
                .calculate_total_fee(recipient(), most, kwu(sat_per_kwu), None)
                .await,
            Ok(all.fee_sats),
            "{coins:?}"
        );
        let prepared = wallet
            .clone()
            .prepare_send_to_address(recipient(), most, kwu(sat_per_kwu), None)
            .await
            .unwrap_or_else(|error| panic!("{coins:?} at {sat_per_kwu}: {error:?}"));
        assert_eq!(prepared.mining_fee_sats(), all.fee_sats);
        assert_eq!(prepared.recipient_amount_sats(), most);
        prepared.cancel().await.unwrap();
        // A sat more is more than the coins hold after the fee.
        assert_eq!(
            wallet
                .clone()
                .prepare_send_to_address(recipient(), most + 1, kwu(sat_per_kwu), None)
                .await
                .err(),
            Some(OnchainWalletError::InsufficientFunds)
        );
        assert_eq!(wallet.held_for_test(), (0, 0));
    }
}

// ── Fee bumps ───────────────────────────────────────────────────────────

#[tokio::test]
async fn a_fee_bump_beats_an_earlier_bump_the_server_lost() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), None)
            .await
            .unwrap(),
    );
    let original_tx = chain.last_broadcast();
    // A bump to 20 sat/vB whose answer is lost. The server then loses the bump and has
    // the original again; other nodes may keep the bump.
    chain.plan_broadcasts(&[FakeBroadcast::AcceptAndLoseReply]);
    let first = wallet
        .clone()
        .bump_fee_by_rbf(original.to_string(), rate(20))
        .await
        .unwrap();
    assert!(
        matches!(first, OnchainSendResult::Unknown { .. }),
        "{first:?}"
    );
    let first_tx = chain.last_broadcast();
    let first_fee = fee_of(&chain, &first_tx);
    chain.drop_tx(first_tx.compute_txid());
    chain.add_tx(original_tx);
    wallet.clone().sync().await.unwrap();
    let counted = listed(&wallet).await;
    assert!(counted.contains(&original.to_string()));
    assert!(!counted.contains(&first_tx.compute_txid().to_string()));
    // The lost bump left the list, and still counts for the fee.
    let rows = pending(&wallet).await;
    assert!(rows
        .iter()
        .all(|row| row.txid != first_tx.compute_txid().to_string()));

    // A node that kept the first bump refuses a second one that pays less than it.
    let floor = named_rate(
        wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(5))
            .await,
    );
    assert_one_sat_per_vbyte_above(
        floor,
        fee_of(&chain, &first_tx) * 1000 / first_tx.weight().to_wu(),
    );
    accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), OnchainFeeRate { sat_per_kwu: floor })
            .await
            .unwrap(),
    );
    let second = chain.last_broadcast();
    assert!(fee_of(&chain, &second) >= first_fee + second.weight().to_wu().div_ceil(4));
}

#[tokio::test]
async fn a_fee_bump_that_added_every_coin_and_fell_short_lacks_funds() {
    // No change to take the fee from. Without a coin to add there is nothing to bump with.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[50_000]).await;
    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 49_700, rate(1), None)
            .await
            .unwrap(),
    );
    assert_eq!(chain.last_broadcast().output.len(), 1);
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), rate(50))
            .await,
        Err(OnchainWalletError::NoChangeOutput)
    );

    // With a coin that does not reach, the funds are short.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[50_000]).await;
    let first: Vec<OnchainOutPoint> = spendable(&wallet).await.iter().map(outpoint).collect();
    fund(&wallet, &chain, 4_000).await;
    wallet.clone().sync().await.unwrap();
    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 49_700, rate(1), Some(first))
            .await
            .unwrap(),
    );
    assert_eq!(chain.last_broadcast().output.len(), 1);
    // Two inputs and an output at 50 sat/vB cost more than the 4,300 sats there are.
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), rate(50))
            .await,
        Err(OnchainWalletError::InsufficientFunds)
    );
    assert_eq!(wallet.held_for_test(), (0, 0));
}

// ── Change addresses ────────────────────────────────────────────────────

#[tokio::test]
async fn the_change_address_of_a_replaced_transaction_stays_taken_until_it_cannot_confirm() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[50_000, 80_000]).await;
    let small: Vec<OnchainOutPoint> = spendable(&wallet)
        .await
        .iter()
        .filter(|coin| coin.value_sats == 50_000)
        .map(outpoint)
        .collect();
    let (first_change, first_index) = wallet.next_change_for_test();
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 49_459, rate(1), Some(small))
            .await
            .unwrap(),
    );
    assert!(chain
        .last_broadcast()
        .output
        .iter()
        .any(|output| output.script_pubkey == first_change));
    // The bump takes all of the change for its fee.
    accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(3))
            .await
            .unwrap(),
    );
    let bump = chain.last_broadcast();
    assert_eq!(bump.output.len(), 1);
    assert_eq!(retired_rows(&wallet), 1);
    // A node that has the original can still get it mined, and then the address is used.
    let (next_change, next_index) = wallet.next_change_for_test();
    assert_ne!(next_change, first_change);
    assert_eq!(next_index, first_index + 1);
    let (_copy, reopened) = open_copy_of(dir.path(), &chain);
    assert_eq!(reopened.next_change_for_test().1, first_index + 1);
    reopened.stop().await.unwrap();

    // The bump confirmed. A reorg could still bring the original back, so its address
    // stays taken until that block is six deep.
    chain.confirm(bump.compute_txid());
    wallet.clone().sync().await.unwrap();
    assert_eq!(retired_rows(&wallet), 1);
    assert_eq!(wallet.next_change_for_test().1, first_index + 1);
    for _ in 0..5 {
        chain.mine();
    }
    wallet.clone().sync().await.unwrap();
    assert_eq!(retired_rows(&wallet), 0);
    assert_eq!(wallet.next_change_for_test().1, first_index);
}

#[tokio::test]
async fn the_change_address_of_a_dismissed_broadcast_stays_taken_and_a_refused_one_is_free() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, dropped) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;
    let change = change_of(&dropped);
    let (_, index) = wallet.next_change_for_test();
    wallet
        .clone()
        .dismiss_dropped_broadcast(dropped.compute_txid().to_string())
        .await
        .unwrap();
    assert!(pending(&wallet).await.is_empty());
    assert_eq!(stored_rows(&wallet), "");
    assert_eq!(retired_rows(&wallet), 1);
    let (next, next_index) = wallet.next_change_for_test();
    assert_ne!(next, change);
    assert_eq!(next_index, index);

    // A send the server refused reached no node: its address is given out again.
    chain.plan_broadcasts(&[FakeBroadcast::Reject(OnchainBroadcastRejection::FeeTooLow)]);
    let refused = wallet
        .clone()
        .send_to_address(address_of(7), 20_000, rate(1), None)
        .await
        .unwrap();
    assert!(
        matches!(refused, OnchainSendResult::Rejected { .. }),
        "{refused:?}"
    );
    assert_eq!(retired_rows(&wallet), 1);
    assert_eq!(wallet.next_change_for_test().1, next_index);

    // Another transaction confirms from the dismissed one's coin: the address is free.
    let spent = dropped.input[0].previous_output;
    let conflict = chain.spend(spent, &[(&recipient(), 90_000)]);
    chain.confirm(conflict);
    wallet.clone().sync().await.unwrap();
    assert_eq!(retired_rows(&wallet), 1);
    for _ in 0..5 {
        chain.mine();
    }
    wallet.clone().sync().await.unwrap();
    assert_eq!(retired_rows(&wallet), 0);
}

// ── Children ────────────────────────────────────────────────────────────

fn ancestor(byte: u8, fee: u64, weight: u64, parents: &[u8]) -> Ancestor {
    Ancestor {
        txid: Txid::from_byte_array([byte; 32]),
        fee,
        weight,
        parents: parents
            .iter()
            .map(|byte| Txid::from_byte_array([*byte; 32]))
            .collect(),
    }
}

#[test]
fn a_child_lifts_only_the_ancestors_a_miner_would_not_take_without_it() {
    // A parent alone.
    assert_eq!(
        left_to_lift(&[ancestor(1, 200, 800, &[])], 1_000),
        (200, 800)
    );
    // A parent that pays the target is mined without the child.
    assert_eq!(left_to_lift(&[ancestor(1, 800, 800, &[])], 1_000), (0, 0));
    // A grandparent that pays well is mined on its own and takes its fee with it.
    let chain = [ancestor(1, 200, 800, &[2]), ancestor(2, 8_000, 600, &[])];
    assert_eq!(left_to_lift(&chain, 1_000), (200, 800));
    // One that pays too little stays with the parent.
    let chain = [ancestor(1, 200, 800, &[2]), ancestor(2, 100, 600, &[])];
    assert_eq!(left_to_lift(&chain, 1_000), (300, 1_400));
    // A grandparent that pays for itself and for the parent takes both.
    let chain = [ancestor(1, 200, 800, &[2]), ancestor(2, 80_000, 600, &[])];
    assert_eq!(left_to_lift(&chain, 1_000), (200, 800));
    // A well paid transaction between two poor ones takes the one above it along, and
    // leaves the one below.
    let chain = [
        ancestor(1, 100, 1_000, &[2]),
        ancestor(2, 5_000, 1_000, &[3]),
        ancestor(3, 100, 1_000, &[]),
    ];
    assert_eq!(left_to_lift(&chain, 1_000), (100, 1_000));
    // Two parents of the parent, one of them paid for.
    let chain = [
        ancestor(1, 100, 1_000, &[2, 3]),
        ancestor(2, 9_000, 1_000, &[]),
        ancestor(3, 50, 1_000, &[]),
    ];
    assert_eq!(left_to_lift(&chain, 1_000), (150, 2_000));
}

#[tokio::test]
async fn a_child_below_a_well_paid_grandparent_lifts_its_parent_to_the_target() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[500_000]).await;
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 20_000, rate(50), None)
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
    assert_eq!(
        parent.input[0].previous_output.txid,
        grandparent.compute_txid()
    );
    let target = rate(20);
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
    // The grandparent is mined for its own fee. What is left has to pay the target.
    let package = kwu_paid(&chain, &[&parent, &child]);
    assert!(package >= target.sat_per_kwu, "{package}");
    assert!(package <= target.sat_per_kwu + 50, "{package}");

    // A grandparent that pays too little is lifted with the parent.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[500_000]).await;
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 20_000, rate(2), None)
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
    let package = kwu_paid(&chain, &[&grandparent, &parent, &child]);
    assert!(package >= target.sat_per_kwu, "{package}");
    assert!(package <= target.sat_per_kwu + 50, "{package}");
}

#[tokio::test]
async fn a_child_leaves_out_the_outputs_that_cost_more_than_they_hold() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    wallet.clone().sync().await.unwrap();
    let address = wallet.clone().new_address().await.unwrap();
    // An incoming payment with two outputs for the wallet, one of 700 sats.
    let parent = chain.receive_outputs(&address, &[700, 200_000]);
    wallet.clone().sync().await.unwrap();
    // At 20 sat/vB an input costs 1,360 sats.
    accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(rate(20)), None)
            .await
            .unwrap(),
    );
    let child = chain.last_broadcast();
    assert_eq!(child.input.len(), 1);
    assert_eq!(child.input[0].previous_output, OutPoint::new(parent, 1));
    assert_eq!(
        child.output[0].value.to_sat() + fee_of(&chain, &child),
        200_000
    );

    // The rate for a target is the rate of the child that is built: without the small
    // output. The parent is the wallet's own here, so its fee is known.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[201_500]).await;
    let own = wallet.clone().new_address().await.unwrap();
    let parent = accepted(
        &wallet
            .clone()
            .send_to_address(own, 700, rate(1), None)
            .await
            .unwrap(),
    );
    let parent_tx = chain.last_broadcast();
    assert_eq!(parent_tx.output.len(), 2);
    let target = rate(20);
    let child_rate = wallet
        .clone()
        .calculate_cpfp_fee_rate_for_target(parent.to_string(), target, None)
        .await
        .unwrap();
    accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(child_rate), None)
            .await
            .unwrap(),
    );
    let child = chain.last_broadcast();
    assert_eq!(child.input.len(), 1);
    let package = kwu_paid(&chain, &[&parent_tx, &child]);
    assert!(package >= target.sat_per_kwu, "{package}");
    assert!(package <= target.sat_per_kwu + 50, "{package}");

    // With no output worth spending there is no child.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    wallet.clone().sync().await.unwrap();
    let address = wallet.clone().new_address().await.unwrap();
    let parent = chain.receive_outputs(&address, &[700, 900]);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        wallet
            .clone()
            .accelerate_by_cpfp(parent.to_string(), Some(rate(20)), None)
            .await,
        Err(OnchainWalletError::UneconomicalOutputs)
    );
    assert_eq!(wallet.held_for_test(), (0, 0));

    // An output worth its own input that leaves dust after the child's fee: the funds
    // are not short of an amount, there is nothing worth sending.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    wallet.clone().sync().await.unwrap();
    let address = wallet.clone().new_address().await.unwrap();
    let parent = chain.receive_outputs(&address, &[600]);
    wallet.clone().sync().await.unwrap();
    for sat_per_vbyte in [3, 4, 6, 9] {
        assert_eq!(
            wallet
                .clone()
                .prepare_accelerate_by_cpfp(parent.to_string(), Some(rate(sat_per_vbyte)), None)
                .await
                .err(),
            Some(OnchainWalletError::UneconomicalOutputs),
            "at {sat_per_vbyte} sat/vB"
        );
    }
    // At a rate that leaves an output the child is made.
    let prepared = wallet
        .clone()
        .prepare_accelerate_by_cpfp(parent.to_string(), Some(rate(1)), None)
        .await
        .unwrap();
    prepared.cancel().await.unwrap();
}

// ── Dropped transactions whose parent is gone ───────────────────────────

#[tokio::test]
async fn a_dropped_child_of_a_replaced_parent_cannot_be_sent_and_is_settled() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let parent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(1), None)
            .await
            .unwrap(),
    );
    let child = accepted(
        &wallet
            .clone()
            .send_to_address(address_of(3), 10_000, rate(1), None)
            .await
            .unwrap(),
    );
    assert_eq!(chain.last_broadcast().input[0].previous_output.txid, parent);
    chain.drop_tx(parent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(pending(&wallet).await.len(), 2);
    assert!(pending(&wallet)
        .await
        .iter()
        .all(|row| row.state == OnchainBroadcastState::Dropped));
    // While the parent is dropped, the child waits for it.
    for result in [
        wallet
            .clone()
            .rebroadcast_transaction(child.to_string())
            .await
            .err(),
        wallet
            .clone()
            .bump_fee_by_rbf(child.to_string(), rate(10))
            .await
            .err(),
    ] {
        assert_eq!(
            result,
            Some(OnchainWalletError::ParentTransactionDropped {
                parent_txid: parent.to_string()
            })
        );
    }

    // The parent is replaced: the child spends an output that will never exist.
    let broadcasts = chain.broadcast_count();
    let bump = accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(parent.to_string(), rate(4))
            .await
            .unwrap(),
    );
    let total = balance(&wallet).await.total_sats;
    for result in [
        wallet
            .clone()
            .rebroadcast_transaction(child.to_string())
            .await
            .err(),
        wallet
            .clone()
            .bump_fee_by_rbf(child.to_string(), rate(10))
            .await
            .err(),
    ] {
        assert_eq!(result, Some(OnchainWalletError::InputsAlreadySpent));
    }
    assert_eq!(chain.broadcast_count(), broadcasts + 1);
    assert_eq!(balance(&wallet).await.total_sats, total);
    let counted = listed(&wallet).await;
    assert!(counted.contains(&bump.to_string()));
    assert!(!counted.contains(&parent.to_string()) && !counted.contains(&child.to_string()));

    // Once the replacement confirms the child can never be valid, and its row goes.
    chain.confirm(bump);
    wallet.clone().sync().await.unwrap();
    assert!(pending(&wallet).await.is_empty());
    let rows = stored_rows(&wallet);
    assert!(
        rows.contains("confirmed:rbf:") && rows.contains("conflicted:send:1"),
        "{rows}"
    );
    for _ in 0..5 {
        chain.mine();
    }
    wallet.clone().sync().await.unwrap();
    assert_eq!(stored_rows(&wallet), "");
    assert_eq!(retired_rows(&wallet), 0);
}

// ── Review round 3 ──────────────────────────────────────────────────────

use OnchainAddressType::{Legacy, NativeSegwit, Taproot};

/// A wallet that watches every address type, with one confirmed coin per entry.
async fn funded_types(
    dir: &std::path::Path,
    chain: &std::sync::Arc<FakeChain>,
    primary: OnchainAddressType,
    coins: &[(OnchainAddressType, u64)],
) -> std::sync::Arc<super::super::wallet::OnchainWallet> {
    let mut config = config(primary);
    config.address_types_to_monitor = [
        OnchainAddressType::Legacy,
        OnchainAddressType::NestedSegwit,
        OnchainAddressType::NativeSegwit,
        OnchainAddressType::Taproot,
    ]
    .into_iter()
    .filter(|address_type| *address_type != primary)
    .collect();
    let wallet = open_with(dir, chain, MNEMONIC, bitcoin::Network::Regtest, config).unwrap();
    for (address_type, sats) in coins {
        let address = wallet
            .clone()
            .new_address_for_type(*address_type)
            .await
            .unwrap();
        chain.receive_confirmed(&address, *sats);
    }
    wallet.clone().sync().await.unwrap();
    wallet
}

#[tokio::test]
async fn coins_are_ranked_by_what_they_add_at_the_fee_rate() {
    // A legacy coin holds one sat more than a taproot one and costs more than twice as
    // much to spend.
    for sat_per_kwu in [250u64, 12_500, 50_000] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded_types(
            dir.path(),
            &chain,
            Taproot,
            &[(Legacy, 100_001), (Taproot, 100_000)],
        )
        .await;
        let automatic = wallet
            .clone()
            .calculate_total_fee(recipient(), 50_000, kwu(sat_per_kwu), None)
            .await
            .unwrap();
        let mut by_coin = Vec::new();
        for coin in spendable(&wallet).await {
            by_coin.push(
                wallet
                    .clone()
                    .calculate_total_fee(
                        recipient(),
                        50_000,
                        kwu(sat_per_kwu),
                        Some(vec![outpoint(&coin)]),
                    )
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(
            Some(automatic),
            by_coin.iter().copied().min(),
            "{by_coin:?}"
        );
        assert_ne!(by_coin[0], by_coin[1]);
    }

    // Several coins needed: the legacy ones are a little larger and add far less.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let mut coins = Vec::new();
    for _ in 0..5 {
        coins.push((Legacy, 20_100));
        coins.push((NativeSegwit, 20_000));
    }
    let wallet = funded_types(dir.path(), &chain, NativeSegwit, &coins).await;
    let all = spendable(&wallet).await;
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), 45_000, kwu(25_000), None)
        .await
        .unwrap();
    let legacy = prepared
        .inputs()
        .iter()
        .filter(|input| {
            all.iter().any(|coin| {
                coin.txid == input.txid && coin.vout == input.vout && coin.value_sats == 20_100
            })
        })
        .count();
    assert_eq!(legacy, 0);
    let segwit: Vec<OnchainOutPoint> = all
        .iter()
        .filter(|coin| coin.value_sats == 20_000)
        .map(outpoint)
        .collect();
    let (count, fee) = (prepared.inputs().len(), prepared.mining_fee_sats());
    prepared.cancel().await.unwrap();
    let named = wallet
        .clone()
        .calculate_total_fee(
            recipient(),
            45_000,
            kwu(25_000),
            Some(segwit[..count].to_vec()),
        )
        .await
        .unwrap();
    assert_eq!(fee, named);
}

#[tokio::test]
async fn a_payment_takes_confirmed_coins_before_the_wallets_own_unconfirmed_change() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[1_000_000, 400_000]).await;
    // A slow payment from the large coin leaves large unconfirmed change.
    let slow = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 100_000, kwu(250), None)
            .await
            .unwrap(),
    );
    assert_eq!(chain.last_broadcast().input.len(), 1);

    // An urgent payment that the confirmed coin covers does not wait behind the slow one.
    let urgent = accepted(
        &wallet
            .clone()
            .send_to_address(address_of(3), 50_000, kwu(25_000), None)
            .await
            .unwrap(),
    );
    let urgent_tx = chain.tx(urgent).unwrap();
    assert!(urgent_tx
        .input
        .iter()
        .all(|input| input.previous_output.txid != slow));

    // When the confirmed coins do not reach, the change is added. This payment waits
    // for its parents.
    let large = accepted(
        &wallet
            .clone()
            .send_to_address(address_of(4), 1_000_000, kwu(250), None)
            .await
            .unwrap(),
    );
    let large_tx = chain.tx(large).unwrap();
    assert!(large_tx
        .input
        .iter()
        .any(|input| input.previous_output.txid == slow));
}

#[tokio::test]
async fn untrusted_unconfirmed_coins_come_last_and_only_where_the_setting_allows() {
    for allowed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let mut config = config(NativeSegwit);
        config.include_untrusted_pending_in_spendable = allowed;
        let wallet = open_with(
            dir.path(),
            &chain,
            MNEMONIC,
            bitcoin::Network::Regtest,
            config,
        )
        .unwrap();
        fund(&wallet, &chain, 100_000).await;
        let address = wallet.clone().new_address().await.unwrap();
        let incoming = chain.receive(&address, 500_000);
        wallet.clone().sync().await.unwrap();

        // The confirmed coin alone, though the incoming one is larger.
        let small = wallet
            .clone()
            .prepare_send_to_address(recipient(), 50_000, kwu(250), None)
            .await
            .unwrap();
        assert!(small
            .inputs()
            .iter()
            .all(|input| input.txid != incoming.to_string()));
        small.cancel().await.unwrap();

        let large = wallet
            .clone()
            .prepare_send_to_address(recipient(), 300_000, kwu(250), None)
            .await;
        match large {
            Ok(prepared) => {
                assert!(allowed);
                assert!(prepared
                    .inputs()
                    .iter()
                    .any(|input| input.txid == incoming.to_string()));
                prepared.cancel().await.unwrap();
            }
            Err(error) => {
                assert!(!allowed);
                assert!(
                    matches!(error, OnchainWalletError::InsufficientFunds),
                    "{error:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_chain_of_unconfirmed_payments_ends_with_a_typed_error_at_the_nodes_limit() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[1_000_000]).await;
    let mut sent = Vec::new();
    let error = loop {
        match wallet
            .clone()
            .send_to_address(recipient(), 1_000, kwu(250), None)
            .await
        {
            Ok(result) => sent.push(accepted(&result)),
            Err(error) => break error,
        }
        assert!(sent.len() <= 30);
    };
    // A node relays a transaction with at most 24 unconfirmed ancestors.
    assert_eq!(error, OnchainWalletError::TooManyUnconfirmedAncestors);
    assert_eq!(sent.len(), 25);
    assert_eq!(chain.broadcast_count(), 25);
    assert_eq!(wallet.held_for_test(), (0, 0));
    // The quote and the send of everything say the same.
    assert_eq!(
        wallet
            .clone()
            .calculate_total_fee(recipient(), 1_000, kwu(250), None)
            .await,
        Err(OnchainWalletError::TooManyUnconfirmedAncestors)
    );
    assert_eq!(
        wallet
            .clone()
            .quote_send_all(recipient(), kwu(250), None)
            .await
            .err(),
        Some(OnchainWalletError::TooManyUnconfirmedAncestors)
    );
    // One confirmation of the first makes room.
    chain.confirm(sent[0]);
    wallet.clone().sync().await.unwrap();
    accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 1_000, kwu(250), None)
            .await
            .unwrap(),
    );
}

#[tokio::test]
async fn a_confirmed_coin_is_chosen_over_a_chain_that_is_full() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[1_000_000]).await;
    for _ in 0..25 {
        accepted(
            &wallet
                .clone()
                .send_to_address(recipient(), 1_000, kwu(250), None)
                .await
                .unwrap(),
        );
    }
    let last = chain.last_broadcast().compute_txid();
    // A new confirmed coin pays, and the send of everything leaves the change at the end
    // of the chain where it is.
    fund(&wallet, &chain, 50_000).await;
    wallet.clone().sync().await.unwrap();
    let paid = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 10_000, kwu(250), None)
            .await
            .unwrap(),
    );
    assert!(chain
        .tx(paid)
        .unwrap()
        .input
        .iter()
        .all(|input| input.previous_output.txid != last));
}

#[tokio::test]
async fn a_transaction_the_wallet_stopped_counting_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    // An incoming payment the server's mempool then loses.
    let address = wallet.clone().new_address().await.unwrap();
    let incoming = chain.receive(&address, 50_000);
    wallet.clone().sync().await.unwrap();
    assert!(listed(&wallet).await.contains(&incoming.to_string()));
    chain.drop_tx(incoming);
    wallet.clone().sync().await.unwrap();
    assert!(!listed(&wallet).await.contains(&incoming.to_string()));
    // It is not confirmed, it is gone.
    assert_eq!(
        wallet
            .clone()
            .accelerate_by_cpfp(incoming.to_string(), Some(kwu(2_500)), None)
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    assert_eq!(
        wallet
            .clone()
            .calculate_cpfp_fee_rate_for_target(incoming.to_string(), kwu(2_500), None)
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(incoming.to_string(), kwu(2_500))
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );

    // The transaction a fee bump replaced, likewise.
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 30_000, kwu(250), None)
            .await
            .unwrap(),
    );
    accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), kwu(1_000))
            .await
            .unwrap(),
    );
    for result in [
        wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), kwu(2_500))
            .await
            .err(),
        wallet
            .clone()
            .accelerate_by_cpfp(original.to_string(), Some(kwu(2_500)), None)
            .await
            .err(),
        wallet
            .clone()
            .rebroadcast_transaction(original.to_string())
            .await
            .err(),
    ] {
        assert_eq!(result, Some(OnchainWalletError::TransactionNotFound));
    }
}

#[tokio::test]
async fn a_transaction_one_account_still_counts_is_not_reported_as_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded_types(
        dir.path(),
        &chain,
        NativeSegwit,
        &[(Legacy, 60_000), (NativeSegwit, 60_000)],
    )
    .await;
    wallet.set_eviction_grace_for_test(0);
    let segwit = spendable(&wallet)
        .await
        .into_iter()
        .find(|coin| coin.account.address_type == NativeSegwit)
        .unwrap();
    // A payment from a coin of each account.
    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 100_000, kwu(250), None)
            .await
            .unwrap(),
    );
    assert_eq!(chain.last_broadcast().input.len(), 2);
    // Another device spends the segwit coin, and that confirms. The legacy account never
    // sees that transaction.
    chain.drop_tx(sent);
    let rival = chain.spend(
        OutPoint::new(segwit.txid.parse().unwrap(), segwit.vout),
        &[(&address_of(8), 59_000)],
    );
    chain.confirm(rival);
    wallet.clone().sync().await.unwrap();
    assert!(!listed(&wallet).await.contains(&sent.to_string()));
    assert_eq!(balance(&wallet).await.total_sats, 60_000);
    // The payment is not confirmed: it lost its coin.
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), kwu(2_500))
            .await,
        Err(OnchainWalletError::InputsAlreadySpent)
    );
    assert_eq!(
        wallet
            .clone()
            .accelerate_by_cpfp(sent.to_string(), Some(kwu(2_500)), None)
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );
}

#[tokio::test]
async fn a_lost_fee_bump_without_change_is_dropped_in_every_account() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded_types(dir.path(), &chain, Taproot, &[(NativeSegwit, 50_000)]).await;
    wallet.set_eviction_grace_for_test(0);
    let quote = wallet
        .clone()
        .quote_send_all(recipient(), kwu(250), None)
        .await
        .unwrap();
    // A segwit coin pays, and a little change goes to the taproot account.
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(
                recipient(),
                quote.recipient_amount_sats - 500,
                kwu(250),
                None,
            )
            .await
            .unwrap(),
    );
    assert_eq!(chain.last_broadcast().output.len(), 2);
    // The bump takes the change for its fee: the taproot account has no part in it.
    let bump = accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), kwu(1_200))
            .await
            .unwrap(),
    );
    assert_eq!(chain.last_broadcast().output.len(), 1);
    wallet.clone().sync().await.unwrap();
    chain.drop_tx(bump);
    for _ in 0..3 {
        wallet.clone().sync().await.unwrap();
        // Neither the bump nor the transaction it replaced counts in any account.
        assert_eq!(stored_rows(&wallet), "dropped:rbf:1");
        let counted = listed(&wallet).await;
        assert!(!counted.contains(&bump.to_string()) && !counted.contains(&original.to_string()));
        assert_eq!(balance(&wallet).await.total_sats, 50_000);
        assert_eq!(spendable(&wallet).await.len(), 1);
        // The lost bump is a dropped entry: a bump of it is laid out, and finds nothing
        // to take a higher fee from in this wallet. It has no child to make.
        assert_eq!(
            wallet
                .clone()
                .prepare_bump_fee_by_rbf(bump.to_string(), kwu(5_000))
                .await
                .err(),
            Some(OnchainWalletError::NoChangeOutput)
        );
        for txid in [bump, original] {
            assert_eq!(
                wallet
                    .clone()
                    .calculate_cpfp_fee_rate_for_target(txid.to_string(), kwu(5_000), None)
                    .await,
                Err(OnchainWalletError::TransactionNotFound)
            );
        }
        assert_eq!(
            wallet
                .clone()
                .bump_fee_by_rbf(original.to_string(), kwu(5_000))
                .await,
            Err(OnchainWalletError::TransactionNotFound)
        );
    }
    resent(
        &wallet
            .clone()
            .rebroadcast_transaction(bump.to_string())
            .await
            .unwrap(),
    );
    assert!(chain.has_tx(bump));
}

#[tokio::test]
async fn a_cpfp_rate_is_named_only_when_the_child_can_pay_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    chain
        .send_prevouts
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (mut named, mut refused) = (0, 0);
    for sats in [600u64, 1_000, 2_000, 5_000] {
        let address = wallet.clone().new_address().await.unwrap();
        let parent = chain.receive(&address, sats);
        wallet.clone().sync().await.unwrap();
        for target in [250u64, 500, 1_000, 2_500, 5_000] {
            match wallet
                .clone()
                .calculate_cpfp_fee_rate_for_target(parent.to_string(), kwu(target), None)
                .await
            {
                // The rate is one the wallet can build a child at.
                Ok(rate) => {
                    named += 1;
                    let child = wallet
                        .clone()
                        .prepare_accelerate_by_cpfp(parent.to_string(), Some(rate), None)
                        .await
                        .unwrap_or_else(|error| {
                            panic!("output {sats}, target {target}, {rate:?}: {error:?}")
                        });
                    child.cancel().await.unwrap();
                }
                Err(error) => {
                    refused += 1;
                    assert_eq!(
                        error,
                        OnchainWalletError::UneconomicalOutputs,
                        "output {sats}, target {target}"
                    );
                }
            }
        }
        chain.confirm(parent);
    }
    assert!(named > 0 && refused > 0, "{named} named, {refused} refused");
}

fn vsize(tx: &Transaction) -> u64 {
    tx.vsize() as u64
}

#[tokio::test]
async fn a_send_forced_onto_a_dropped_payments_coin_pays_as_a_replacement_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000, 100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    // Two payments to the address at 20 sat/vB, which the server then loses. Other nodes
    // may hold them still.
    let mut lost = Vec::new();
    for _ in 0..2 {
        let sent = accepted(
            &wallet
                .clone()
                .send_to_address(recipient(), 95_000, kwu(5_000), None)
                .await
                .unwrap(),
        );
        lost.push(chain.last_broadcast());
        assert_eq!(chain.last_broadcast().compute_txid(), sent);
    }
    assert!(inputs(&lost[0]).is_disjoint(&inputs(&lost[1])));
    let lost_fees: u64 = lost.iter().map(|tx| fee_of(&chain, tx)).sum();
    for tx in &lost {
        chain.drop_tx(tx.compute_txid());
    }
    wallet.clone().sync().await.unwrap();

    // A new payment has to spend a coin of each, and a node that holds them takes it
    // only as a replacement: more fee than both together plus its own size, at a higher
    // rate than either. The wallet does not pay that on its own. Every call names the
    // rate that would do.
    let too_low = |error: OnchainWalletError| match error {
        OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu } => min_sat_per_kwu,
        other => panic!("{other:?}"),
    };
    let min = too_low(
        wallet
            .clone()
            .calculate_total_fee(recipient(), 20_000, kwu(250), None)
            .await
            .unwrap_err(),
    );
    assert!(min > 5_000 + 200, "{min}");
    for asked in [250, 5_000, min - 1] {
        let named = [
            wallet
                .clone()
                .calculate_total_fee(recipient(), 20_000, kwu(asked), None)
                .await
                .unwrap_err(),
            wallet
                .clone()
                .prepare_send_to_address(recipient(), 20_000, kwu(asked), None)
                .await
                .err()
                .unwrap(),
            wallet
                .clone()
                .send_to_address(recipient(), 20_000, kwu(asked), None)
                .await
                .unwrap_err(),
        ];
        for error in named {
            assert_eq!(too_low(error), min, "asked {asked}");
        }
    }
    assert_eq!(chain.broadcast_count(), 2);

    // At that rate it is made, and pays that rate and no more.
    let quote = wallet
        .clone()
        .calculate_total_fee(recipient(), 20_000, kwu(min), None)
        .await
        .unwrap();
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), 20_000, kwu(min), None)
        .await
        .unwrap();
    assert_eq!(prepared.mining_fee_sats(), quote);
    accepted(&prepared.clone().broadcast().await.unwrap());
    let sent = chain.last_broadcast();
    let fee = fee_of(&chain, &sent);
    assert!(
        fee >= lost_fees + vsize(&sent),
        "{fee} < {lost_fees} + {}",
        vsize(&sent)
    );
    // Signatures are a byte or two shorter than the fee was set for.
    let at_rate = |weight: u64| (min * weight).div_ceil(1000);
    assert!(fee >= at_rate(sent.weight().to_wu()));
    assert!(fee <= at_rate(sent.weight().to_wu() + 16 * sent.input.len() as u64 + 16) + 2);
    for tx in &lost {
        assert!(!inputs(&sent).is_disjoint(&inputs(tx)));
        assert!(
            fee * vsize(tx) > fee_of(&chain, tx) * vsize(&sent),
            "the rate is not above the replaced one's"
        );
    }
    // One satoshi per 1000 units less would not have paid for it.
    assert!(
        at_rate(sent.weight().to_wu()) - sent.weight().to_wu().div_ceil(1000)
            < lost_fees + vsize(&sent) + 3
    );
}

#[tokio::test]
async fn a_send_of_everything_onto_a_dropped_payments_coin_pays_as_a_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let lost = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 50_000, kwu(5_000), None)
            .await
            .unwrap(),
    );
    let lost_tx = chain.last_broadcast();
    chain.drop_tx(lost);
    wallet.clone().sync().await.unwrap();
    // The quote and the send name the same rate, and at that rate agree on the fee.
    let asked_low = [
        wallet
            .clone()
            .quote_send_all(recipient(), kwu(250), None)
            .await
            .unwrap_err(),
        wallet
            .clone()
            .send_all_to_address(recipient(), kwu(250), None)
            .await
            .unwrap_err(),
        wallet
            .clone()
            .calculate_send_all_fee(recipient(), kwu(250), None)
            .await
            .unwrap_err(),
    ];
    let min = match &asked_low[0] {
        OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu } => *min_sat_per_kwu,
        other => panic!("{other:?}"),
    };
    assert!(asked_low.iter().all(|error| *error == asked_low[0]));
    assert!(min > 5_000 + 200, "{min}");
    let quote = wallet
        .clone()
        .quote_send_all(recipient(), kwu(min), None)
        .await
        .unwrap();
    accepted(
        &wallet
            .clone()
            .send_all_to_address(recipient(), kwu(min), None)
            .await
            .unwrap(),
    );
    let sent = chain.last_broadcast();
    let fee = fee_of(&chain, &sent);
    assert_eq!(fee, quote.fee_sats);
    assert_eq!(sent.output[0].value.to_sat(), quote.recipient_amount_sats);
    assert!(fee >= fee_of(&chain, &lost_tx) + vsize(&sent));
    assert!(fee * vsize(&lost_tx) > fee_of(&chain, &lost_tx) * vsize(&sent));
    assert!(
        fee <= (min * (sent.weight().to_wu() + 16 * sent.input.len() as u64 + 16)).div_ceil(1000)
            + 2
    );
}

#[tokio::test]
async fn a_transaction_that_may_fund_a_channel_is_not_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000]).await;
    let coins = spendable(&wallet).await;
    let coin = |at: usize| OutPoint::new(coins[at].txid.parse().unwrap(), coins[at].vout);
    let change = wallet.clone().new_address().await.unwrap();
    // The old Lightning node on the same seed funded a channel: a transaction this store
    // has no row of, with a pay-to-witness-script-hash output.
    let channel = bitcoin::Address::p2wsh(
        &bitcoin::ScriptBuf::from_bytes(vec![0x51]),
        bitcoin::Network::Regtest,
    )
    .to_string();
    let funding = chain.spend(coin(0), &[(&channel, 60_000), (&change, 39_000)]);
    // One without such an output, for comparison.
    let plain = chain.spend(coin(1), &[(&address_of(6), 60_000), (&change, 39_000)]);
    wallet.clone().sync().await.unwrap();

    // A replacement has another txid, and the channel would never open.
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(funding.to_string(), kwu(2_500))
            .await,
        Err(OnchainWalletError::TransactionMayFundChannel)
    );
    assert_eq!(
        wallet
            .clone()
            .prepare_bump_fee_by_rbf(funding.to_string(), kwu(2_500))
            .await
            .err(),
        Some(OnchainWalletError::TransactionMayFundChannel)
    );
    assert_eq!(chain.broadcast_count(), 0);
    // The other is refused for what it is: it does not signal that it can be replaced.
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(plain.to_string(), kwu(2_500))
            .await,
        Err(OnchainWalletError::TransactionNotReplaceable)
    );
    // A child leaves the txid alone.
    let child = accepted(
        &wallet
            .clone()
            .accelerate_by_cpfp(funding.to_string(), Some(kwu(2_500)), None)
            .await
            .unwrap(),
    );
    assert!(chain.has_tx(funding) && chain.has_tx(child));

    // A send of this wallet to such an address is its own, and can be bumped.
    let own = accepted(
        &wallet
            .clone()
            .send_to_address(channel, 10_000, kwu(250), None)
            .await
            .unwrap(),
    );
    accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(own.to_string(), kwu(2_500))
            .await
            .unwrap(),
    );
}

// ── Review round 4 ──────────────────────────────────────────────────────

/// A wallet with `small` confirmed coins of `each` sats and large unconfirmed change of
/// its own, behind a payment made at `parent` sat/vB.
async fn with_small_coins_and_own_change(
    dir: &std::path::Path,
    chain: &Arc<FakeChain>,
    small: usize,
    each: u64,
    parent: u64,
) -> (Arc<OnchainWallet>, Txid) {
    let wallet = open(dir, chain);
    let big = fund(&wallet, chain, 100_000_000).await;
    wallet.clone().sync().await.unwrap();
    let first = accepted(
        &wallet
            .clone()
            .send_to_address(
                recipient(),
                100_000,
                rate(parent),
                Some(vec![OnchainOutPoint {
                    txid: big.txid.to_string(),
                    vout: big.vout,
                }]),
            )
            .await
            .unwrap(),
    );
    let address = wallet.clone().new_address().await.unwrap();
    for _ in 0..small / 50 {
        let txid = chain.receive_outputs(&address, &vec![each; 50]);
        chain.confirm(txid);
    }
    wallet.clone().sync().await.unwrap();
    (wallet, first)
}

#[tokio::test]
async fn own_change_behind_a_transaction_that_pays_the_rate_is_as_good_as_confirmed() {
    // The transaction before the change pays the rate asked for, or more: a miner takes
    // it as soon as it would take the payment, so the payment waits for nothing.
    for (small, each, parent, asked) in [
        (50usize, 10_000u64, 20u64, 20u64),
        (50, 10_000, 50, 20),
        (200, 5_000, 20, 10),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let (wallet, first) =
            with_small_coins_and_own_change(dir.path(), &chain, small, each, parent).await;
        let amount = each * small as u64 * 7 / 10;
        let quote = wallet
            .clone()
            .calculate_total_fee(address_of(0x44), amount, rate(asked), None)
            .await
            .unwrap();
        let sent = accepted(
            &wallet
                .clone()
                .send_to_address(address_of(0x44), amount, rate(asked), None)
                .await
                .unwrap(),
        );
        let tx = chain.tx(sent).unwrap();
        assert_eq!(tx.input.len(), 1, "{small} coins of {each}");
        assert_eq!(tx.input[0].previous_output.txid, first);
        assert_eq!(fee_of(&chain, &tx), quote);
        // One input at the rate, where the confirmed coins alone would have been dozens.
        assert!(quote < 200 * asked, "{quote}");
    }
}

#[tokio::test]
async fn own_change_behind_a_slow_transaction_is_weighed_against_the_confirmed_coins() {
    // The transaction before the change pays 1 sat/vB. A payment at 20 sat/vB from the
    // change waits for it, unless something lifts it.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, first) = with_small_coins_and_own_change(dir.path(), &chain, 50, 10_000, 1).await;

    // One confirmed coin pays a small amount: nothing waits.
    let small = accepted(
        &wallet
            .clone()
            .send_to_address(address_of(0x44), 5_000, rate(20), None)
            .await
            .unwrap(),
    );
    let small_tx = chain.tx(small).unwrap();
    assert!(small_tx
        .input
        .iter()
        .all(|input| input.previous_output.txid != first));

    // 14,000 takes two confirmed coins, about 4,800 sats of fees. From the change it is
    // one input and 2,800, but with the 2,700 the slow transaction lacks it is dearer: the
    // confirmed coins pay.
    let middle = accepted(
        &wallet
            .clone()
            .send_to_address(address_of(0x46), 14_000, rate(20), None)
            .await
            .unwrap(),
    );
    let middle_tx = chain.tx(middle).unwrap();
    assert!(middle_tx
        .input
        .iter()
        .all(|input| input.previous_output.txid != first));

    // 350,000 takes about forty of the small coins, 57,000 sats of fees. From the change
    // it is one input, and bringing the slow transaction to 20 sat/vB would cost about
    // 2,700 more: far cheaper, so the change pays.
    let quote = wallet
        .clone()
        .calculate_total_fee(address_of(0x45), 350_000, rate(20), None)
        .await
        .unwrap();
    assert!(quote < 4_000, "{quote}");
    let large = accepted(
        &wallet
            .clone()
            .send_to_address(address_of(0x45), 350_000, rate(20), None)
            .await
            .unwrap(),
    );
    let large_tx = chain.tx(large).unwrap();
    assert_eq!(large_tx.input.len(), 1);
    assert_eq!(large_tx.input[0].previous_output.txid, first);
    // The payment pays its own rate and no more: it does not lift the slow one itself.
    assert_eq!(fee_of(&chain, &large_tx), quote);
    assert!(quote * 1000 <= 5_000 * (large_tx.weight().to_wu() + 40));
}

#[tokio::test]
async fn a_chain_that_is_full_is_named_only_when_its_coins_would_have_paid() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[10_000_000, 20_000]).await;
    for step in 0..25u8 {
        let coin = spendable(&wallet)
            .await
            .into_iter()
            .max_by_key(|coin| coin.value_sats)
            .unwrap();
        accepted(
            &wallet
                .clone()
                .send_to_address(
                    address_of(0x10 + step),
                    10_000,
                    rate(1),
                    Some(vec![outpoint(&coin)]),
                )
                .await
                .unwrap(),
        );
    }
    let spendable_sats = balance(&wallet).await.spendable_sats;
    // The change at the end of the chain would pay this one: the chain is in the way.
    assert_eq!(
        wallet
            .clone()
            .calculate_total_fee(address_of(0x70), 5_000_000, rate(1), None)
            .await,
        Err(OnchainWalletError::TooManyUnconfirmedAncestors)
    );
    // More than the wallet holds: the chain is not what is in the way.
    for amount in [50_000_000, spendable_sats + 1] {
        assert_eq!(
            wallet
                .clone()
                .calculate_total_fee(address_of(0x70), amount, rate(1), None)
                .await,
            Err(OnchainWalletError::InsufficientFunds)
        );
        assert_eq!(
            wallet
                .clone()
                .prepare_send_to_address(address_of(0x70), amount, rate(1), None)
                .await
                .err(),
            Some(OnchainWalletError::InsufficientFunds)
        );
    }
    // The confirmed coin still pays what it can.
    accepted(
        &wallet
            .clone()
            .send_to_address(address_of(0x70), 15_000, rate(1), None)
            .await
            .unwrap(),
    );
}

/// A payment that needs a coin a lost transaction spent takes it with as few of the
/// other coins as pay the amount, not with every one of them.
#[tokio::test]
async fn a_payment_onto_a_coin_of_a_lost_transaction_takes_as_few_coins_as_pay_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let mut coins = vec![1_000_000u64; 100];
    coins.push(50_000_000);
    let wallet = funded(dir.path(), &chain, &coins).await;
    wallet.set_eviction_grace_for_test(0);
    let all = spendable(&wallet).await;
    let big = all
        .iter()
        .find(|coin| coin.value_sats == 50_000_000)
        .unwrap();
    let sent = wallet
        .clone()
        .send_to_address(
            address_of(0x51),
            100_000,
            rate(50),
            Some(vec![outpoint(big)]),
        )
        .await
        .unwrap();
    chain.drop_tx(txid(&sent));
    wallet.clone().sync().await.unwrap();
    wallet.clone().sync().await.unwrap();
    // More than the hundred small coins hold: the large one has to go in.
    let amount = 100_500_000u64;
    let prepared = at_the_rate_named(rate(1), |rate| {
        wallet
            .clone()
            .prepare_send_to_address(recipient(), amount, rate, None)
    })
    .await
    .unwrap();
    let inputs = prepared.inputs();
    assert!(inputs.contains(&outpoint(big)));
    // The large coin, fifty-one of the others for the amount, and one for the fee.
    assert!(inputs.len() <= 53, "{} inputs", inputs.len());
    prepared.cancel().await.unwrap();
}

/// A payment that only a large coin and a coin a lost transaction spent can make is
/// made, whatever the small coins beside them are worth at the rate the lost one asks.
#[tokio::test]
async fn a_payment_takes_a_coin_of_a_lost_transaction_that_small_coins_would_not_be_worth() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let mut coins = vec![1_000_000u64, 80_000];
    coins.extend([1_000; 49]);
    let wallet = funded(dir.path(), &chain, &coins).await;
    wallet.set_eviction_grace_for_test(0);
    let all = spendable(&wallet).await;
    let coin = |sats: u64| outpoint(all.iter().find(|coin| coin.value_sats == sats).unwrap());
    let sent = wallet
        .clone()
        .send_to_address(address_of(0x60), 40_000, rate(30), Some(vec![coin(80_000)]))
        .await
        .unwrap();
    chain.drop_tx(txid(&sent));
    wallet.clone().sync().await.unwrap();
    wallet.clone().sync().await.unwrap();
    let prepared = at_the_rate_named(rate(1), |rate| {
        wallet
            .clone()
            .prepare_send_to_address(address_of(0x61), 1_060_000, rate, None)
    })
    .await
    .unwrap();
    let inputs = prepared.inputs();
    assert!(inputs.contains(&coin(1_000_000)) && inputs.contains(&coin(80_000)));
    prepared.cancel().await.unwrap();
}

/// A coin that a dear lost transaction spends is left alone when the free coins and one
/// that a cheap lost transaction spends pay the amount, though it holds the most.
#[tokio::test]
async fn a_payment_prefers_the_coin_of_a_cheap_lost_transaction_to_that_of_a_dear_one() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[50_000, 100_000, 40_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let all = spendable(&wallet).await;
    let coin = |sats: u64| outpoint(all.iter().find(|coin| coin.value_sats == sats).unwrap());
    for (byte, sats, at) in [(0x60, 100_000, 600), (0x62, 40_000, 1)] {
        let sent = wallet
            .clone()
            .send_to_address(address_of(byte), 5_000, rate(at), Some(vec![coin(sats)]))
            .await
            .unwrap();
        chain.drop_tx(txid(&sent));
    }
    wallet.clone().sync().await.unwrap();
    wallet.clone().sync().await.unwrap();
    let prepared = at_the_rate_named(rate(1), |rate| {
        wallet
            .clone()
            .prepare_send_to_address(address_of(0x61), 80_000, rate, None)
    })
    .await
    .unwrap();
    let inputs = prepared.inputs();
    assert_eq!(inputs.len(), 2);
    assert!(inputs.contains(&coin(50_000)) && inputs.contains(&coin(40_000)));
    assert!(prepared.mining_fee_sats() < 1_000);
    prepared.cancel().await.unwrap();
}

/// With coins of two address types, the layout from one type alone is not taken when
/// that one cannot pay what the lost transaction on its coin asks.
#[tokio::test]
async fn a_layout_of_one_address_type_that_cannot_pay_its_rival_is_not_taken() {
    use OnchainAddressType::{NativeSegwit, Taproot};
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open_mixed(dir.path(), &chain);
    fund_type(&wallet, &chain, Taproot, 100_000).await;
    fund_type(&wallet, &chain, NativeSegwit, 50_000).await;
    wallet.clone().sync().await.unwrap();
    wallet.set_eviction_grace_for_test(0);
    let coins = spendable(&wallet).await;
    let large = coins
        .iter()
        .find(|coin| coin.value_sats == 100_000)
        .unwrap();
    // A payment from the large coin at 50 sat/vB, lost.
    let lost = wallet
        .clone()
        .send_to_address(
            address_of(0x51),
            20_000,
            rate(50),
            Some(vec![outpoint(large)]),
        )
        .await
        .unwrap();
    let OnchainSendResult::Accepted {
        fee_sats: lost_fee, ..
    } = lost
    else {
        panic!("{lost:?}");
    };
    chain.drop_tx(txid(&lost));
    wallet.clone().sync().await.unwrap();
    wallet.clone().sync().await.unwrap();
    // The large coin alone holds this, and never with what the lost payment asks on
    // top. With the other coin the wallet pays it at a little above the lost one's rate.
    let amount = 100_000 - lost_fee - 20;
    let named = named_rate(
        wallet
            .clone()
            .calculate_total_fee(recipient(), amount, rate(2), None)
            .await,
    );
    assert!(named < rate(60).sat_per_kwu, "{named}");
    let prepared = wallet
        .clone()
        .prepare_send_to_address(recipient(), amount, kwu(named), None)
        .await
        .unwrap();
    assert_eq!(prepared.inputs().len(), 2);
    prepared.cancel().await.unwrap();
}

/// A payment to the address of a dropped payment has to spend a coin of it. When that
/// coin is unconfirmed, a coin of another lost transaction that did not spend from the
/// same parent is not added: a node that holds only that one would see the payment add
/// an unconfirmed coin, and refuse it.
#[tokio::test]
async fn a_forced_unconfirmed_coin_keeps_out_the_coin_of_a_rival_that_did_not_spend_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 60_000]).await;
    wallet.set_eviction_grace_for_test(0);
    let coins = spendable(&wallet).await;
    let big = coins
        .iter()
        .find(|coin| coin.value_sats == 100_000)
        .unwrap();
    let small = coins.iter().find(|coin| coin.value_sats == 60_000).unwrap();
    // A first payment from the large coin: its change is the wallet's unconfirmed coin.
    let first = accepted(
        &wallet
            .clone()
            .send_to_address(address_of(0x51), 30_000, rate(2), Some(vec![outpoint(big)]))
            .await
            .unwrap(),
    );
    let change: Vec<OnchainWalletUtxo> = spendable(&wallet)
        .await
        .into_iter()
        .filter(|coin| coin.txid == first.to_string())
        .collect();
    assert_eq!(change.len(), 1);
    // A payment from that change, lost.
    let to = address_of(0x52);
    let from_change = accepted(
        &wallet
            .clone()
            .send_to_address(
                to.clone(),
                20_000,
                rate(2),
                Some(vec![outpoint(&change[0])]),
            )
            .await
            .unwrap(),
    );
    chain.drop_tx(from_change);
    wallet.clone().sync().await.unwrap();
    wallet.clone().sync().await.unwrap();
    // A payment from the small confirmed coin, lost too.
    let other = accepted(
        &wallet
            .clone()
            .send_to_address(
                address_of(0x53),
                20_000,
                rate(2),
                Some(vec![outpoint(small)]),
            )
            .await
            .unwrap(),
    );
    chain.drop_tx(other);
    wallet.clone().sync().await.unwrap();
    wallet.clone().sync().await.unwrap();
    assert_eq!(pending(&wallet).await.len(), 3);

    // To the first address again, for more than the change holds: the small coin is
    // the only other one, and it is under a transaction that did not spend the change.
    assert_eq!(
        at_the_rate_named(rate(2), |rate| {
            wallet
                .clone()
                .prepare_send_to_address(to.clone(), 100_000, rate, None)
        })
        .await
        .err(),
        Some(OnchainWalletError::InsufficientFunds)
    );
    // What the change holds alone is paid from it.
    let prepared = at_the_rate_named(rate(2), |rate| {
        wallet
            .clone()
            .prepare_send_to_address(to.clone(), 40_000, rate, None)
    })
    .await
    .unwrap();
    assert_eq!(prepared.inputs(), vec![outpoint(&change[0])]);
    prepared.cancel().await.unwrap();
}
