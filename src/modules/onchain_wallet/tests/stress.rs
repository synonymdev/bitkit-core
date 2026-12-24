//! Random calls from several tasks at once, with writes that fail and a wallet that is
//! stopped part way. Afterwards the wallet settles: after a few syncs its list says what
//! the server has, nothing is held or left half done, no call failed with `Internal`,
//! and a copy opened from the disk shows the same rows, transactions and balance.
//!
//! The calls are picked by chance and their order by the scheduler, so a run is not
//! repeated by a seed. The `_long` test runs more rounds, for after a change to how
//! sends are recorded, written or settled.

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bitcoin::{OutPoint, Txid};

use super::super::errors::OnchainWalletError;
use super::super::types::*;
use super::send::*;
use super::support::*;

const WAIT: Duration = Duration::from_secs(20);

fn pick(n: usize) -> usize {
    rand::random::<u32>() as usize % n.max(1)
}

async fn stress(fail: u8, tasks: usize, steps: usize, stop_after_ms: Option<u64>) {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    chain.send_prevouts.store(true, Ordering::SeqCst);
    let wallet = funded(dir.path(), &chain, &[60_000; 14]).await;
    wallet.set_eviction_grace_for_test(0);
    wallet.set_unknown_dismiss_age_for_test(0);
    // The rule the app runs with: a transaction is dropped at the second miss, a minute
    // after the first. Half the syncs below come that minute later.
    wallet.set_misses_before_drop_for_test(2);
    // A second address type, which the tasks turn off and on.
    wallet
        .clone()
        .add_address_type_to_monitor(OnchainAddressType::Taproot)
        .await
        .unwrap();
    for _ in 0..5 {
        fund_type(&wallet, &chain, OnchainAddressType::Taproot, 60_000).await;
    }
    wallet.clone().sync().await.unwrap();
    let mut handles = Vec::new();
    for task in 0..tasks {
        let wallet = wallet.clone();
        let chain = chain.clone();
        handles.push(tokio::spawn(async move {
            let mut errors: Vec<String> = Vec::new();
            let mut note = |what: &str, error: OnchainWalletError| {
                if matches!(error, OnchainWalletError::Internal { .. }) {
                    errors.push(format!("{what}: {error:?}"));
                }
            };
            for _ in 0..steps {
                let rows = wallet
                    .clone()
                    .list_pending_broadcasts()
                    .await
                    .unwrap_or_default();
                let any_row = (!rows.is_empty()).then(|| rows[pick(rows.len())].clone());
                let plan = match pick(10) {
                    0 => FakeBroadcast::Lose,
                    1 => FakeBroadcast::AcceptAndLoseReply,
                    2 => FakeBroadcast::Reject(OnchainBroadcastRejection::FeeTooLow),
                    3 => FakeBroadcast::Panic,
                    _ => FakeBroadcast::Accept,
                };
                match pick(19) {
                    0 | 1 => {
                        chain.plan_broadcasts(&[plan]);
                        if let Err(e) = wallet
                            .clone()
                            .send_to_address(
                                address_of(task as u8 % 3 + 1),
                                12_000,
                                rate(1 + pick(3) as u64),
                                None,
                            )
                            .await
                        {
                            note("send", e);
                        }
                    }
                    2 => {
                        match wallet
                            .clone()
                            .prepare_send_to_address(address_of(0x77), 9_000, rate(2), None)
                            .await
                        {
                            Ok(prepared) => match pick(3) {
                                0 => {
                                    chain.plan_broadcasts(&[plan]);
                                    if let Err(e) = prepared.clone().broadcast().await {
                                        note("prepared broadcast", e);
                                    }
                                }
                                1 => {
                                    let _ = prepared.clone().cancel().await;
                                }
                                _ => drop(prepared),
                            },
                            Err(e) => note("prepare", e),
                        }
                    }
                    3 | 4 => {
                        if let Some(row) = any_row {
                            chain.plan_broadcasts(&[plan]);
                            if let Err(e) = wallet
                                .clone()
                                .bump_fee_by_rbf(row.txid, rate(6 + pick(30) as u64))
                                .await
                            {
                                note("bump", e);
                            }
                        }
                    }
                    5 | 6 => {
                        if let Some(row) = any_row {
                            chain.plan_broadcasts(&[plan]);
                            if let Err(e) = wallet.clone().rebroadcast_transaction(row.txid).await {
                                note("rebroadcast", e);
                            }
                        }
                    }
                    7 => {
                        if let Some(row) = any_row {
                            if let Err(e) = wallet.clone().dismiss_dropped_broadcast(row.txid).await
                            {
                                note("dismiss", e);
                            }
                        }
                    }
                    8 => {
                        if let Some(row) = any_row {
                            chain.plan_broadcasts(&[plan]);
                            let destination = (pick(2) == 0).then(|| address_of(2));
                            if let Err(e) = wallet
                                .clone()
                                .accelerate_by_cpfp(row.txid, Some(rate(8)), destination)
                                .await
                            {
                                note("cpfp", e);
                            }
                        }
                    }
                    9..=11 => {
                        if pick(2) == 0 {
                            wallet.age_misses_for_test(60);
                        }
                        if let Err(e) = wallet.clone().sync().await {
                            note("sync", e);
                        }
                    }
                    12 => {
                        if let Some(row) = any_row {
                            // Another task may have confirmed it since the rows were read.
                            chain.drop_unconfirmed(row.txid.parse().unwrap());
                        }
                    }
                    13 => {
                        if let Some(row) = any_row {
                            let txid: Txid = row.txid.parse().unwrap();
                            if chain.has_tx(txid) {
                                chain.confirm(txid);
                            }
                        }
                    }
                    14 => {
                        let url = if pick(2) == 0 {
                            SERVER
                        } else {
                            "tcp://127.0.0.1:60002"
                        };
                        let _ = wallet.clone().set_electrum_server(url.to_string()).await;
                    }
                    15 => {
                        chain.plan_broadcasts(&[plan]);
                        if let Err(e) = wallet
                            .clone()
                            .send_all_to_address(address_of(task as u8 % 3 + 1), rate(2), None)
                            .await
                        {
                            note("send all", e);
                        }
                    }
                    17 => {
                        let taproot = OnchainAddressType::Taproot;
                        let changed = if pick(2) == 0 {
                            wallet
                                .clone()
                                .remove_address_type_from_monitor(taproot)
                                .await
                        } else {
                            wallet.clone().add_address_type_to_monitor(taproot).await
                        };
                        if let Err(e) = changed {
                            note("type", e);
                        }
                    }
                    16 => {
                        if let Err(e) = wallet.clone().new_address().await {
                            note("address", e);
                        }
                    }
                    _ => {
                        match fail {
                            1 => wallet.store_for_test().fail_writes(pick(2) == 0),
                            2 => wallet.store_for_test().fail_commits(pick(2) == 0),
                            _ => {}
                        }
                        if let Err(e) = wallet.clone().balance().await {
                            note("balance", e);
                        }
                        if let Err(e) = wallet.clone().list_spendable_outputs().await {
                            note("spendable", e);
                        }
                    }
                }
            }
            errors
        }));
    }
    if let Some(ms) = stop_after_ms {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        tokio::time::timeout(WAIT, wallet.clone().stop())
            .await
            .expect("stop hung")
            .unwrap();
    }
    let mut errors = Vec::new();
    for handle in handles {
        let joined = tokio::time::timeout(Duration::from_secs(240), handle)
            .await
            .expect("a task hung: deadlock?")
            .expect("a task panicked");
        errors.extend(joined);
    }
    assert!(errors.is_empty(), "internal errors: {errors:#?}");

    let wallet = if stop_after_ms.is_some() {
        drop(wallet);
        let reopened = open(dir.path(), &chain);
        reopened.set_eviction_grace_for_test(0);
        reopened.set_misses_before_drop_for_test(2);
        reopened
    } else {
        wallet
    };
    wallet.store_for_test().fail_writes(false);
    wallet.store_for_test().fail_commits(false);
    // The type ends turned on, as the wallet opened from the store below has it.
    let _ = wallet
        .clone()
        .add_address_type_to_monitor(OnchainAddressType::Taproot)
        .await;
    chain.broadcast_plan.lock().unwrap().clear();
    wallet
        .clone()
        .set_electrum_server(SERVER.to_string())
        .await
        .unwrap();
    for _ in 0..3 {
        wallet.age_misses_for_test(60);
        tokio::time::timeout(WAIT, wallet.clone().sync())
            .await
            .expect("sync hung")
            .unwrap();
    }
    assert_eq!(wallet.held_for_test(), (0, 0), "coins left held");

    let txs = wallet.clone().list_transactions().await.unwrap();
    let all: Vec<_> = chain.broadcasts.lock().unwrap().clone();
    let coins: HashSet<(String, u32)> = spendable(&wallet)
        .await
        .into_iter()
        .map(|coin| (coin.txid, coin.vout))
        .collect();
    let mut spent: HashSet<OutPoint> = HashSet::new();
    for tx in &txs {
        let Some(full) = all
            .iter()
            .find(|full| full.compute_txid().to_string() == tx.txid)
        else {
            continue;
        };
        for input in &full.input {
            assert!(
                spent.insert(input.previous_output),
                "two listed transactions spend {}",
                input.previous_output
            );
            assert!(
                !coins.contains(&(
                    input.previous_output.txid.to_string(),
                    input.previous_output.vout
                )),
                "a spent coin is offered: {} confirmed={} at the server={} row {} of {} inputs, loaded {:?}",
                &tx.txid[..6],
                tx.is_confirmed,
                chain.has_tx(full.compute_txid()),
                wallet.store_for_test().query_for_test(&format!(
                    "SELECT COALESCE(group_concat(state || ':' || kind), 'no row')
                     FROM broadcasts WHERE txid = '{}'",
                    tx.txid
                )),
                full.input.len(),
                wallet.loaded_accounts_for_test()
            );
        }
    }
    let mut odd: Vec<String> = Vec::new();
    for _ in 0..6 {
        odd.clear();
        let txs = wallet.clone().list_transactions().await.unwrap();
        let rows = pending(&wallet).await;
        let listed_ids: HashSet<String> = txs.iter().map(|tx| tx.txid.clone()).collect();
        for row in &rows {
            let at_server = chain.has_tx(row.txid.parse().unwrap());
            let is_listed = listed_ids.contains(&row.txid);
            let describe = format!(
                "{} {:?} {:?} attempts={} listed={is_listed} server={at_server}",
                &row.txid[..6],
                row.state,
                row.kind,
                row.attempts
            );
            match row.state {
                OnchainBroadcastState::Dropped if is_listed => {
                    odd.push(format!("dropped but listed: {describe}"))
                }
                OnchainBroadcastState::Accepted if !at_server => {
                    odd.push(format!("accepted, not at server: {describe}"))
                }
                OnchainBroadcastState::Accepted | OnchainBroadcastState::Unknown if !is_listed => {
                    odd.push(format!("live row, not listed: {describe}"))
                }
                _ => {}
            }
        }
        for tx in txs.iter().filter(|tx| !tx.is_confirmed) {
            if !chain.has_tx(tx.txid.parse().unwrap()) {
                odd.push(format!("listed pending, not at server: {}", &tx.txid[..6]));
            }
        }
        // A transaction the server holds that spends this wallet's coins is listed.
        for full in &all {
            let txid = full.compute_txid();
            if chain.has_tx(txid) && !listed_ids.contains(&txid.to_string()) {
                // With its stored row, and what else spends its coins: whether the
                // server has that one, whether it is listed, and its row.
                let row_of = |txid: Txid| {
                    wallet.store_for_test().query_for_test(&format!(
                        "SELECT COALESCE(group_concat(state || ':' || kind), 'no row')
                         FROM broadcasts WHERE txid = '{txid}'"
                    ))
                };
                let rivals: Vec<String> = all
                    .iter()
                    .filter(|other| other.compute_txid() != txid)
                    .filter(|other| !inputs(other).is_disjoint(&inputs(full)))
                    .map(|other| {
                        let other = other.compute_txid();
                        format!(
                            "{} server={} listed={} {}",
                            &other.to_string()[..6],
                            chain.has_tx(other),
                            listed_ids.contains(&other.to_string()),
                            row_of(other)
                        )
                    })
                    .collect();
                odd.push(format!(
                    "at the server, not listed: {} {} confirmed={} inputs={} beside {rivals:?}",
                    &txid.to_string()[..6],
                    row_of(txid),
                    chain.is_confirmed(txid),
                    full.input.len(),
                ));
            }
        }
        if odd.is_empty() {
            break;
        }
        wallet.age_misses_for_test(60);
        tokio::time::timeout(WAIT, wallet.clone().sync())
            .await
            .expect("sync hung")
            .unwrap();
    }

    // What is on disk is what is in memory.
    let memory_balance = balance(&wallet).await;
    let memory_rows = pending(&wallet).await;
    let mut memory_txs = listed(&wallet).await;
    memory_txs.sort();
    let memory_retired = retired_rows(&wallet);
    let (copy, closed) = open_copy_of(dir.path(), &chain);
    closed.clone().stop().await.unwrap();
    drop(closed);
    let mut both = config(OnchainAddressType::NativeSegwit);
    both.address_types_to_monitor = vec![OnchainAddressType::Taproot];
    let reopened = open_with(
        copy.path(),
        &chain,
        MNEMONIC,
        bitcoin::Network::Regtest,
        both,
    )
    .unwrap();
    let mut disk_txs = listed(&reopened).await;
    disk_txs.sort();
    assert_eq!(pending(&reopened).await, memory_rows, "rows differ on disk");
    assert_eq!(disk_txs, memory_txs, "transactions differ on disk");
    assert_eq!(
        balance(&reopened).await,
        memory_balance,
        "balance differs on disk"
    );
    assert_eq!(retired_rows(&reopened), memory_retired);
    assert!(odd.is_empty(), "{odd:#?}");
}
/// What fails during a run.
const NOTHING: u8 = 0;
const WRITES: u8 = 1;
const COMMITS: u8 = 2;

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn random_calls_from_several_tasks_keep_the_wallet_whole() {
    for fail in [NOTHING, WRITES, COMMITS, COMMITS] {
        stress(fail, 6, 40, None).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn random_calls_and_a_stop_leave_a_store_that_opens_and_settles() {
    for round in 0..3 {
        stress(NOTHING, 6, 60, Some(150 + 240 * round)).await;
    }
}

/// `STRESS_ROUNDS` rounds of each kind, 8 when it is not set.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "long: run after a change to how sends are recorded, written or settled"]
async fn random_calls_from_several_tasks_keep_the_wallet_whole_long() {
    let rounds: u64 = std::env::var("STRESS_ROUNDS")
        .ok()
        .and_then(|rounds| rounds.parse().ok())
        .unwrap_or(8);
    for round in 0..rounds {
        stress(NOTHING, 6, 40, None).await;
        stress(WRITES, 6, 40, None).await;
        stress(COMMITS, 6, 40, None).await;
        stress(NOTHING, 6, 60, Some(150 + 120 * (round % 10))).await;
    }
}
