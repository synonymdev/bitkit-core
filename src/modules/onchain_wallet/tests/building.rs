//! How transactions are built: which coins a payment takes, what a fee bump and a child
//! pay, and how long it takes in a large wallet.

use std::io::Write;
use std::time::{Duration, Instant};

use bitcoin::hashes::Hash;
use bitcoin::{OutPoint, Transaction, Txid};

use super::super::errors::OnchainWalletError;
use super::super::types::*;
use super::super::wallet::send_for_test::{left_to_lift, Ancestor};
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
    let rows = pending(&wallet).await;
    assert!(rows.iter().any(|row| {
        row.txid == first_tx.compute_txid().to_string()
            && row.state == OnchainBroadcastState::Dropped
    }));

    // A node that kept the first bump refuses a second one that pays less than it.
    let floor = fee_of(&chain, &first_tx) * 1000 / first_tx.weight().to_wu() + 251;
    assert_eq!(
        wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(5))
            .await,
        Err(OnchainWalletError::ReplacementFeeTooLow {
            min_sat_per_kwu: floor
        })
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

    // The bump confirmed: the original never will, and its address is free again.
    chain.confirm(bump.compute_txid());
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
        rows.starts_with("confirmed:rbf:") && !rows.contains(','),
        "{rows}"
    );
}
