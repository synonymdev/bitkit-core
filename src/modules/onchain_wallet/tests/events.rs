//! Events against the fake server: what each change to the list tells, when, and how often.

use std::sync::Arc;
use std::time::Instant;

use bitcoin::{OutPoint, Txid};

use super::super::types::*;
use super::super::wallet::OnchainWallet;
use super::send::*;
use super::support::*;
use crate::modules::activity::ActivityDB;

use OnchainAddressType::{NativeSegwit, Taproot};
use OnchainBroadcastRejection as Rejection;

pub(super) async fn pending_events(wallet: &Arc<OnchainWallet>) -> Vec<OnchainWalletEvent> {
    wallet.clone().list_pending_events(1_000).await.unwrap()
}

/// Reads every pending event and acknowledges them.
pub(super) async fn take_events(wallet: &Arc<OnchainWallet>) -> Vec<OnchainWalletEvent> {
    let mut all = Vec::new();
    loop {
        let events = pending_events(wallet).await;
        let Some(last) = events.last() else {
            return all;
        };
        wallet.clone().acknowledge_events(last.id).await.unwrap();
        let first = wallet.clone().list_pending_events(1).await.unwrap();
        assert!(first.iter().all(|next| next.id > last.id), "not deleted");
        all.extend(events);
    }
}

fn short(txid: &str) -> &str {
    &txid[..6]
}

/// An event in a line: its kind, the start of its txid, and its flags.
pub(super) fn told(event: &OnchainWalletEvent) -> String {
    let kind = match &event.kind {
        OnchainWalletEventKind::Received { .. } => "received".to_string(),
        OnchainWalletEventKind::Confirmed { block_height, .. } => {
            format!("confirmed at {block_height}")
        }
        OnchainWalletEventKind::Replaced { conflicts } => {
            let by: Vec<&str> = conflicts.iter().map(|txid| short(txid)).collect();
            format!("replaced by {}", by.join(","))
        }
        OnchainWalletEventKind::Reorged => "reorged".to_string(),
        OnchainWalletEventKind::Evicted => "evicted".to_string(),
    };
    format!(
        "{} {kind}{}{}",
        short(&event.txid),
        if event.own { " own" } else { "" },
        if event.history { " history" } else { "" },
    )
}

async fn take(wallet: &Arc<OnchainWallet>) -> Vec<String> {
    take_events(wallet).await.iter().map(told).collect()
}

fn id(txid: Txid) -> String {
    txid.to_string()[..6].to_string()
}

pub(super) fn transaction(event: &OnchainWalletEvent) -> &OnchainEventTransaction {
    match &event.kind {
        OnchainWalletEventKind::Received { transaction }
        | OnchainWalletEventKind::Confirmed { transaction, .. } => transaction,
        other => panic!("no transaction in {other:?}"),
    }
}

/// A synced wallet with nothing in it, so that what comes next is no first scan.
async fn synced(dir: &std::path::Path, chain: &Arc<FakeChain>) -> Arc<OnchainWallet> {
    let wallet = funded(dir, chain, &[]).await;
    assert_eq!(take(&wallet).await, Vec::<String>::new());
    wallet
}

#[tokio::test]
async fn a_payment_is_received_confirmed_reorged_and_confirmed_in_another_block() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = synced(dir.path(), &chain).await;
    let address = wallet.clone().new_address().await.unwrap();
    let txid = chain.receive(&address, 50_000);

    wallet.clone().sync().await.unwrap();
    let events = take_events(&wallet).await;
    assert_eq!(
        events.iter().map(told).collect::<Vec<_>>(),
        [format!("{} received", id(txid))]
    );
    let found = transaction(&events[0]);
    assert_eq!(found.amount_sats, 50_000);
    assert_eq!(found.address.as_deref(), Some(address.as_str()));
    assert_eq!(found.fee_sats, None);
    assert_eq!(found.inputs.len(), 1);
    assert_eq!(found.outputs.len(), 1);
    assert_eq!(found.outputs[0].value, 50_000);
    assert_eq!(
        found.outputs[0].scriptpubkey_type.as_deref(),
        Some("p2wpkh")
    );
    assert_eq!(
        found.outputs[0].scriptpubkey_address.as_deref(),
        Some(address.as_str())
    );
    assert!(found.first_seen > 0);

    // Nothing changed: nothing is told.
    wallet.clone().sync().await.unwrap();
    assert_eq!(take(&wallet).await, Vec::<String>::new());

    let height = chain.confirm(txid);
    wallet.clone().sync().await.unwrap();
    let events = take_events(&wallet).await;
    assert_eq!(
        events.iter().map(told).collect::<Vec<_>>(),
        [format!("{} confirmed at {height}", id(txid))]
    );
    let OnchainWalletEventKind::Confirmed {
        block_hash,
        block_time,
        ..
    } = &events[0].kind
    else {
        panic!("not confirmed");
    };
    let listed = wallet.clone().list_transactions().await.unwrap();
    assert_eq!(listed[0].confirmation_block_hash.as_ref(), Some(block_hash));
    assert_eq!(listed[0].confirmation_time, Some(*block_time));

    chain.reorg_from(height);
    wallet.clone().sync().await.unwrap();
    assert_eq!(take(&wallet).await, [format!("{} reorged", id(txid))]);

    chain.mine();
    let height = chain.confirm(txid);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        take(&wallet).await,
        [format!("{} confirmed at {height}", id(txid))]
    );
}

#[tokio::test]
async fn a_payment_first_found_in_a_block_is_only_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = synced(dir.path(), &chain).await;
    let address = wallet.clone().new_address().await.unwrap();
    let txid = chain.receive_confirmed(&address, 50_000);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        take(&wallet).await,
        [format!("{} confirmed at {}", id(txid), chain.tip())]
    );
}

#[tokio::test]
async fn what_a_full_scan_finds_is_marked_as_history() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    let old = chain.receive_confirmed(&address, 50_000);
    let waiting = chain.receive(&address, 20_000);

    // The first sync of an account is a full scan.
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        take(&wallet).await,
        [
            format!("{} received history", id(waiting)),
            format!("{} confirmed at {} history", id(old), chain.tip()),
        ]
    );

    // What an incremental sync finds is news, also about a transaction of the first scan.
    let new = chain.receive(&address, 30_000);
    chain.confirm(waiting);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        take(&wallet).await,
        [
            format!("{} received", id(new)),
            format!("{} confirmed at {}", id(waiting), chain.tip()),
        ]
    );

    // A full scan the app asks for can find old payments too.
    let late = chain.receive_confirmed(&address, 10_000);
    wallet.clone().full_scan(None).await.unwrap();
    assert_eq!(
        take(&wallet).await,
        [format!("{} confirmed at {} history", id(late), chain.tip())]
    );
}

#[tokio::test]
async fn a_payment_its_sender_replaced_is_replaced_by_the_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = synced(dir.path(), &chain).await;
    let address = wallet.clone().new_address().await.unwrap();
    let first = chain.receive(&address, 50_000);
    wallet.clone().sync().await.unwrap();
    assert_eq!(take(&wallet).await, [format!("{} received", id(first))]);

    // The sender spends the same coin in another transaction.
    let coin = chain.tx(first).unwrap().input[0].previous_output;
    chain.drop_tx(first);
    let second = chain.spend(coin, &[(&address, 49_000)]);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        take(&wallet).await,
        [
            format!("{} received", id(second)),
            format!("{} replaced by {}", id(first), id(second)),
        ]
    );
}

#[tokio::test]
async fn a_payment_the_server_lost_is_evicted_and_received_when_it_is_back() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = synced(dir.path(), &chain).await;
    let address = wallet.clone().new_address().await.unwrap();
    let txid = chain.receive(&address, 50_000);
    let tx = chain.tx(txid).unwrap();
    wallet.clone().sync().await.unwrap();
    take(&wallet).await;

    chain.drop_tx(txid);
    wallet.clone().sync().await.unwrap();
    assert_eq!(take(&wallet).await, [format!("{} evicted", id(txid))]);

    chain.add_tx(tx.as_ref().clone());
    wallet.clone().sync().await.unwrap();
    assert_eq!(take(&wallet).await, [format!("{} received", id(txid))]);
}

#[tokio::test]
async fn a_payments_address_is_the_first_foreign_output_that_has_one() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = synced(dir.path(), &chain).await;
    let coin = fund(&wallet, &chain, 100_000).await;
    wallet.clone().sync().await.unwrap();
    take(&wallet).await;
    // Another device of the seed pays, with a data output in front.
    let pays = |script: bitcoin::ScriptBuf, sats: u64| bitcoin::TxOut {
        value: bitcoin::Amount::from_sat(sats),
        script_pubkey: script,
    };
    let data = bitcoin::ScriptBuf::new_op_return([7u8; 8]);
    let txid = chain.add_tx(bitcoin::Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![bitcoin::TxIn {
            previous_output: coin,
            ..Default::default()
        }],
        output: vec![pays(data, 0), pays(recipient_script(), 99_000)],
    });
    wallet.clone().sync().await.unwrap();
    let events = take_events(&wallet).await;
    assert_eq!(
        events.iter().map(told).collect::<Vec<_>>(),
        [format!("{} received", id(txid))]
    );
    let sent = transaction(&events[0]);
    assert_eq!(sent.amount_sats, -100_000);
    assert_eq!(sent.address, Some(recipient()));
    assert_eq!(sent.outputs[0].scriptpubkey_address, None);
}

#[tokio::test]
async fn a_transaction_over_two_accounts_is_one_event() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open_mixed(dir.path(), &chain);
    wallet.clone().sync().await.unwrap();
    let segwit = wallet.clone().new_address().await.unwrap();
    let taproot = wallet.clone().new_address_for_type(Taproot).await.unwrap();
    let coin = OutPoint::new(Txid::from_raw_hash(bitcoin::hashes::Hash::all_zeros()), 7);
    let txid = chain.spend(coin, &[(&segwit, 30_000), (&taproot, 20_000)]);

    wallet.clone().sync().await.unwrap();
    let events = take_events(&wallet).await;
    assert_eq!(
        events.iter().map(told).collect::<Vec<_>>(),
        [format!("{} received", id(txid))]
    );
    assert_eq!(transaction(&events[0]).amount_sats, 50_000);

    chain.confirm(txid);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        take(&wallet).await,
        [format!("{} confirmed at {}", id(txid), chain.tip())]
    );
}

#[tokio::test]
async fn a_send_is_told_as_the_apps_own_once_it_has_an_answer_and_a_refused_one_never() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000, 100_000]).await;
    take(&wallet).await;

    // A send that cannot be stored tells nothing.
    wallet.store_for_test().fail_writes(true);
    assert!(wallet
        .clone()
        .send_to_address(recipient(), 40_000, rate(2), None)
        .await
        .is_err());
    wallet.store_for_test().fail_writes(false);
    assert_eq!(take(&wallet).await, Vec::<String>::new());

    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );
    let events = take_events(&wallet).await;
    assert_eq!(
        events.iter().map(told).collect::<Vec<_>>(),
        [format!("{} received own", id(sent))]
    );
    let found = transaction(&events[0]);
    let fee = found.fee_sats.unwrap();
    assert_eq!(found.amount_sats, -(40_000 + fee as i64));
    assert_eq!(found.address, Some(recipient()));
    assert!(found.fee_rate.unwrap().sat_per_kwu >= 500);

    // Refused: the wallet took it back, and the list is as it was before the send.
    chain.plan_broadcasts(&[FakeBroadcast::Reject(Rejection::FeeTooLow)]);
    let refused = wallet
        .clone()
        .send_to_address(recipient(), 30_000, rate(2), None)
        .await
        .unwrap();
    assert!(matches!(refused, OnchainSendResult::Rejected { .. }));
    assert_eq!(take(&wallet).await, Vec::<String>::new());

    // No answer: it stays, so it is told.
    chain.plan_broadcasts(&[FakeBroadcast::AcceptAndLoseReply]);
    let unknown = txid(
        &wallet
            .clone()
            .send_to_address(recipient(), 30_000, rate(2), None)
            .await
            .unwrap(),
    );
    assert_eq!(
        take(&wallet).await,
        [format!("{} received own", id(unknown))]
    );

    // A refused fee bump puts the original back before anything was told.
    chain.plan_broadcasts(&[FakeBroadcast::Reject(Rejection::FeeTooLow)]);
    wallet
        .clone()
        .bump_fee_by_rbf(sent.to_string(), rate(8))
        .await
        .unwrap();
    assert_eq!(take(&wallet).await, Vec::<String>::new());

    let bump = accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(sent.to_string(), rate(10))
            .await
            .unwrap(),
    );
    assert_eq!(
        take(&wallet).await,
        [
            format!("{} received own", id(bump)),
            format!("{} replaced by {} own", id(sent), id(bump)),
        ]
    );

    // A sync that finds what the wallet already lists tells nothing, and a confirmation
    // is the chain's doing.
    wallet.clone().sync().await.unwrap();
    assert_eq!(take(&wallet).await, Vec::<String>::new());
    chain.confirm(bump);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        take(&wallet).await,
        [format!("{} confirmed at {}", id(bump), chain.tip())]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_tells_nothing_while_its_broadcast_waits_and_a_crash_then_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000, 100_000]).await;
    take(&wallet).await;
    let sent = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );
    take(&wallet).await;

    let (started, release) = pause_next_broadcast(&chain);
    let bumping = tokio::spawn(wallet.clone().bump_fee_by_rbf(sent.to_string(), rate(10)));
    wait_for(started).await;
    // The transaction is stored and the wallet lists it, and nothing is told yet: not by
    // the send's own write, and not by another write meanwhile.
    let listed_now = listed(&wallet).await;
    assert!(!listed_now.contains(&sent.to_string()));
    assert_eq!(listed_now.len(), 3);
    assert_eq!(pending_events(&wallet).await, Vec::new());
    wallet.clone().new_address().await.unwrap();
    assert_eq!(pending_events(&wallet).await, Vec::new());

    // A process that died here finds the transaction at its next start, and tells it.
    let (_copy_dir, copy) = open_copy_of(dir.path(), &chain);
    let after_crash = take(&copy).await;
    assert_eq!(after_crash.len(), 2, "{after_crash:?}");
    assert!(after_crash[0].ends_with("received own"));
    assert!(after_crash[1].starts_with(&format!("{} replaced by", id(sent))));
    copy.clone().stop().await.unwrap();

    release.send(()).unwrap();
    let bump = accepted(&bumping.await.unwrap().unwrap());
    assert_eq!(
        take(&wallet).await,
        [
            format!("{} received own", id(bump)),
            format!("{} replaced by {} own", id(sent), id(bump)),
        ]
    );
    assert_eq!(after_crash[0], format!("{} received own", id(bump)));
}

#[tokio::test]
async fn a_send_with_no_answer_is_told_again_at_each_start_until_it_is_settled() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    take(&wallet).await;
    chain.plan_broadcasts(&[FakeBroadcast::AcceptAndLoseReply]);
    let sent = txid(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );
    assert_eq!(take(&wallet).await, [format!("{} received own", id(sent))]);
    wallet.clone().stop().await.unwrap();

    let wallet = open(dir.path(), &chain);
    assert_eq!(take(&wallet).await, [format!("{} received own", id(sent))]);
    // A sync finds it at the server: the row is settled.
    wallet.clone().sync().await.unwrap();
    assert_eq!(take(&wallet).await, Vec::<String>::new());
    wallet.clone().stop().await.unwrap();

    let wallet = open(dir.path(), &chain);
    assert_eq!(take(&wallet).await, Vec::<String>::new());
}

#[tokio::test]
async fn unanswered_bumps_of_an_unanswered_send_are_told_at_every_start_in_any_order() {
    for bumps in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = funded(dir.path(), &chain, &[100_000, 100_000]).await;
        take(&wallet).await;
        // No send gets an answer, so every row stays unanswered.
        chain.plan_broadcasts(&[FakeBroadcast::AcceptAndLoseReply; 3]);
        let mut versions = vec![txid(
            &wallet
                .clone()
                .send_to_address(recipient(), 40_000, rate(2), None)
                .await
                .unwrap(),
        )];
        for bump in 1..=bumps {
            let last = versions.last().unwrap().to_string();
            versions.push(txid(
                &wallet
                    .clone()
                    .bump_fee_by_rbf(last, rate(10 * bump))
                    .await
                    .unwrap(),
            ));
        }
        let told = take(&wallet).await;
        assert_eq!(told.len(), 1 + 2 * bumps as usize, "{told:?}");
        wallet.clone().stop().await.unwrap();

        // The newest is told again, and so is every one it stands for: the app may have
        // an activity of each. The rows are kept in a map, whose order changes from one
        // start to the next.
        let newest = *versions.last().unwrap();
        let mut expected = vec![format!("{} received own", id(newest))];
        for old in &versions[..versions.len() - 1] {
            expected.push(format!("{} replaced by {} own", id(*old), id(newest)));
        }
        expected.sort();
        for _ in 0..24 {
            let wallet = open(dir.path(), &chain);
            let mut told = take(&wallet).await;
            told.sort();
            assert_eq!(told, expected);
            wallet.clone().stop().await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_fee_bump_of_a_dropped_send_is_told_as_its_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let (wallet, _) = with_a_dropped_send(dir.path(), &chain, &[100_000, 100_000]).await;
    let told = take(&wallet).await;
    let dropped = told.last().unwrap()[..6].to_string();
    assert_eq!(told.last().unwrap(), &format!("{dropped} evicted"));
    let dropped_txid = pending(&wallet).await[0].txid.clone();
    assert_eq!(&dropped_txid[..6], dropped);

    // Refused, the bump leaves nothing. Accepted, it is told in place of the dropped one,
    // which no event would link to it otherwise.
    chain.plan_broadcasts(&[FakeBroadcast::Reject(Rejection::FeeTooLow)]);
    wallet
        .clone()
        .bump_fee_by_rbf(dropped_txid.clone(), rate(8))
        .await
        .unwrap();
    assert_eq!(take(&wallet).await, Vec::<String>::new());
    let bump = accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(dropped_txid, rate(10))
            .await
            .unwrap(),
    );
    assert_eq!(
        take(&wallet).await,
        [
            format!("{} received own", id(bump)),
            format!("{dropped} replaced by {} own", id(bump)),
        ]
    );
    wallet.clone().sync().await.unwrap();
    assert_eq!(take(&wallet).await, Vec::<String>::new());
}

#[tokio::test]
async fn the_events_of_a_write_that_failed_come_once_with_the_next_write() {
    for fail_at_commit in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = synced(dir.path(), &chain).await;
        let address = wallet.clone().new_address().await.unwrap();
        let txid = chain.receive(&address, 50_000);

        if fail_at_commit {
            wallet.store_for_test().fail_commits(true);
        } else {
            wallet.store_for_test().fail_writes(true);
        }
        assert!(wallet.clone().sync().await.is_err());
        // The wallet lists it from memory, and the store has no event of it.
        assert!(listed(&wallet).await.contains(&txid.to_string()));
        wallet.store_for_test().fail_commits(false);
        wallet.store_for_test().fail_writes(false);
        assert_eq!(pending_events(&wallet).await, Vec::new());

        // Any write that succeeds stores the change and its event.
        wallet.clone().new_address().await.unwrap();
        assert_eq!(take(&wallet).await, [format!("{} received", id(txid))]);
        wallet.clone().sync().await.unwrap();
        assert_eq!(take(&wallet).await, Vec::<String>::new());

        // And what is on disk is the same: no event twice after a restart.
        wallet.clone().stop().await.unwrap();
        let wallet = open(dir.path(), &chain);
        wallet.clone().sync().await.unwrap();
        assert_eq!(take(&wallet).await, Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_dismissal_whose_write_failed_tells_nothing_and_the_one_that_is_stored_tells_it_once() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet.set_unknown_dismiss_age_for_test(0);
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let sent = txid(
        &wallet
            .clone()
            .send_to_address(recipient(), 40_000, rate(2), None)
            .await
            .unwrap(),
    );
    take(&wallet).await;

    wallet.store_for_test().fail_commits(true);
    assert!(wallet
        .clone()
        .dismiss_dropped_broadcast(sent.to_string())
        .await
        .is_err());
    wallet.store_for_test().fail_commits(false);
    // The dismissal did not happen: the transaction is listed, and a later write has
    // nothing to tell.
    assert!(listed(&wallet).await.contains(&sent.to_string()));
    wallet.clone().new_address().await.unwrap();
    assert_eq!(take(&wallet).await, Vec::<String>::new());

    wallet
        .clone()
        .dismiss_dropped_broadcast(sent.to_string())
        .await
        .unwrap();
    assert_eq!(take(&wallet).await, [format!("{} evicted own", id(sent))]);
}

#[tokio::test]
async fn events_stay_until_they_are_acknowledged_also_over_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = synced(dir.path(), &chain).await;
    let address = wallet.clone().new_address().await.unwrap();
    for sats in [10_000, 20_000, 30_000] {
        chain.receive(&address, sats);
        wallet.clone().sync().await.unwrap();
    }
    let all = pending_events(&wallet).await;
    assert_eq!(all.len(), 3);
    assert!(all[0].id < all[1].id && all[1].id < all[2].id);
    let amounts: Vec<i64> = all.iter().map(|e| transaction(e).amount_sats).collect();
    assert_eq!(amounts, [10_000, 20_000, 30_000]);
    // A limit gives the oldest.
    let two = wallet.clone().list_pending_events(2).await.unwrap();
    assert_eq!(two, all[..2]);
    assert_eq!(wallet.clone().list_pending_events(0).await.unwrap(), []);

    // The app stops between the sync and the acknowledgement.
    wallet.clone().stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    assert_eq!(pending_events(&wallet).await, all);

    wallet.clone().acknowledge_events(all[1].id).await.unwrap();
    assert_eq!(pending_events(&wallet).await, all[2..]);
    // Again, and an id no event has: neither is an error, neither takes more away.
    wallet.clone().acknowledge_events(all[1].id).await.unwrap();
    wallet.clone().acknowledge_events(0).await.unwrap();
    assert_eq!(pending_events(&wallet).await, all[2..]);
    wallet.clone().acknowledge_events(u64::MAX).await.unwrap();
    assert_eq!(pending_events(&wallet).await, Vec::new());

    // An id is never used twice, also after every event was deleted and a restart.
    wallet.clone().stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    chain.receive(&address, 40_000);
    wallet.clone().sync().await.unwrap();
    let next = pending_events(&wallet).await;
    assert_eq!(next.len(), 1);
    assert!(next[0].id > all[2].id);

    // After `stop` the events are not read.
    wallet.clone().stop().await.unwrap();
    assert!(wallet.clone().list_pending_events(10).await.is_err());
    assert!(wallet.clone().acknowledge_events(1).await.is_err());
}

#[tokio::test]
async fn changing_the_accounts_the_app_sees_tells_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = funded(dir.path(), &chain, &[100_000]).await;
    wallet
        .clone()
        .add_address_type_to_monitor(Taproot)
        .await
        .unwrap();
    fund_type(&wallet, &chain, Taproot, 70_000).await;
    wallet.clone().sync().await.unwrap();
    take(&wallet).await;
    assert_eq!(listed(&wallet).await.len(), 2);

    wallet
        .clone()
        .remove_address_type_from_monitor(Taproot)
        .await
        .unwrap();
    assert_eq!(listed(&wallet).await.len(), 1);
    wallet.clone().new_address().await.unwrap();
    assert_eq!(take(&wallet).await, Vec::<String>::new());

    wallet
        .clone()
        .add_address_type_to_monitor(Taproot)
        .await
        .unwrap();
    assert_eq!(listed(&wallet).await.len(), 2);
    wallet.clone().sync().await.unwrap();
    assert_eq!(take(&wallet).await, Vec::<String>::new());

    wallet
        .clone()
        .set_primary_address_type(Taproot)
        .await
        .unwrap();
    wallet
        .clone()
        .remove_address_type_from_monitor(NativeSegwit)
        .await
        .unwrap();
    assert_eq!(listed(&wallet).await.len(), 1);
    wallet.clone().sync().await.unwrap();
    assert_eq!(take(&wallet).await, Vec::<String>::new());

    // A change that waits for a write that failed is told before the accounts change.
    let address = wallet.clone().new_address().await.unwrap();
    let txid = chain.receive(&address, 5_000);
    wallet.store_for_test().fail_commits(true);
    assert!(wallet.clone().sync().await.is_err());
    assert!(wallet
        .clone()
        .add_address_type_to_monitor(NativeSegwit)
        .await
        .is_err());
    wallet.store_for_test().fail_commits(false);
    wallet
        .clone()
        .add_address_type_to_monitor(NativeSegwit)
        .await
        .unwrap();
    assert_eq!(take(&wallet).await, [format!("{} received", id(txid))]);
}

/// Times, printed with `--nocapture`: a sync that finds `EVENTS_TIMING_TXS` transactions
/// (1,000 unless set), reading their events, applying them to an empty activity list,
/// and what a new address and a send cost with that many stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a measurement"]
async fn the_time_of_a_thousand_transactions() {
    let count: u64 = std::env::var("EVENTS_TIMING_TXS")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(1_000);
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = synced(dir.path(), &chain).await;
    let mut addresses = Vec::new();
    for _ in 0..100 {
        addresses.push(wallet.clone().new_address().await.unwrap());
    }
    for n in 0..count {
        let txid = chain.receive(&addresses[(n % 100) as usize], 10_000 + n);
        if n % 2 == 0 {
            chain.confirm(txid);
        }
    }
    let started = Instant::now();
    wallet.clone().sync().await.unwrap();
    let synced_in = started.elapsed();

    let started = Instant::now();
    let events = take_events(&wallet).await;
    let read_in = started.elapsed();
    assert_eq!(events.len() as u64, count);

    let mut activities = ActivityDB::new(dir.path().join("activity.db").to_str().unwrap()).unwrap();
    let started = Instant::now();
    let created = activities
        .apply_onchain_wallet_events("bitkit", &events)
        .unwrap();
    let applied_in = started.elapsed();
    assert_eq!(created.len() as u64, count);
    let started = Instant::now();
    assert!(activities
        .apply_onchain_wallet_events("bitkit", &events)
        .unwrap()
        .is_empty());
    let applied_again_in = started.elapsed();

    let mut address_times = Vec::new();
    for _ in 0..20 {
        let started = Instant::now();
        wallet.clone().new_address().await.unwrap();
        address_times.push(started.elapsed());
    }
    address_times.sort();
    let mut send_times = Vec::new();
    for _ in 0..5 {
        let started = Instant::now();
        accepted(
            &wallet
                .clone()
                .send_to_address(recipient(), 5_000, rate(2), None)
                .await
                .unwrap(),
        );
        send_times.push(started.elapsed());
    }
    send_times.sort();
    let started = Instant::now();
    wallet.clone().sync().await.unwrap();
    let quiet_sync_in = started.elapsed();

    use std::io::Write;
    writeln!(
        std::io::stderr(),
        "{count} transactions: sync {synced_in:?}, read and acknowledge events {read_in:?}, \
         apply {applied_in:?}, apply again {applied_again_in:?}, new address median {:?}, \
         send median {:?}, quiet sync {quiet_sync_in:?}",
        address_times[address_times.len() / 2],
        send_times[send_times.len() / 2],
    )
    .unwrap();
}
