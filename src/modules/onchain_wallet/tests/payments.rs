//! The rule that keeps one payment from being paid twice, checked on random histories.
//!
//! A payment is every transaction made for it: the first send, its fee bumps, and a later
//! send to the same address that was made while none of them had a settled outcome. While
//! no server lists one of them and none is in a block, any that was handed to a server may
//! still confirm. So a new send to one of the payment's addresses must share an input with
//! each of them, or fail, unless the app dismissed it.
//!
//! The test keeps its own record of what was handed over and reads the wallet only through
//! its exported calls. The server forgets transactions and gets them back, answers are
//! lost, the wallet restarts, a miner confirms whatever was ever handed over, and the last
//! block is reorganised away.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bitcoin::{ScriptBuf, Transaction, Txid};

use super::super::errors::OnchainWalletError;
use super::super::types::*;
use super::super::wallet::{OnchainWallet, PreparedOnchainSend};
use super::send::*;
use super::support::*;

use OnchainBroadcastRejection as Rejection;

/// A small generator with a seed, so a failing history can be run again.
struct Dice(u64);

impl Dice {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

/// A transaction the wallet handed to the server.
struct Handed {
    tx: Transaction,
    /// The payments it belongs to, as the rule above gives them.
    payments: Vec<usize>,
    /// Whether a node can have it: some hand-over was not refused.
    in_network: bool,
    dismissed: bool,
}

#[derive(Default)]
struct Model {
    handed: Vec<Handed>,
    by_txid: HashMap<Txid, usize>,
    payments: usize,
    /// Blocks a transaction of the wallet was confirmed in. Kept low: a row is given up
    /// six blocks after its transaction confirmed, which is past what this test covers.
    blocks: usize,
}

fn script(address: &str) -> ScriptBuf {
    address
        .parse::<bitcoin::Address<_>>()
        .unwrap()
        .assume_checked()
        .script_pubkey()
}

fn pays(tx: &Transaction, to: &ScriptBuf) -> bool {
    tx.output.iter().any(|output| output.script_pubkey == *to)
}

fn shares_input(a: &Transaction, b: &Transaction) -> bool {
    !inputs(a).is_disjoint(&inputs(b))
}

/// What the app can see of the outcomes: the entries a server lists, and the confirmed
/// transactions.
async fn settled_txids(wallet: &Arc<OnchainWallet>) -> HashSet<String> {
    let mut settled: HashSet<String> = pending(wallet)
        .await
        .into_iter()
        .filter(|row| row.state == OnchainBroadcastState::Accepted)
        .map(|row| row.txid)
        .collect();
    let transactions = wallet.clone().list_transactions().await.unwrap();
    settled.extend(
        transactions
            .into_iter()
            .filter(|tx| tx.is_confirmed)
            .map(|tx| tx.txid),
    );
    settled
}

impl Model {
    /// The payments to `to` that have no settled outcome, by what the app can see.
    fn unsettled_payments(&self, to: &ScriptBuf, settled: &HashSet<String>) -> Vec<usize> {
        let live = |handed: &&Handed| handed.in_network && !handed.dismissed;
        let settled_payments: HashSet<usize> = self
            .handed
            .iter()
            .filter(|handed| settled.contains(&handed.tx.compute_txid().to_string()))
            .flat_map(|handed| handed.payments.iter().copied())
            .collect();
        let mut payments: Vec<usize> = self
            .handed
            .iter()
            .filter(live)
            .filter(|handed| pays(&handed.tx, to))
            .flat_map(|handed| handed.payments.iter().copied())
            .filter(|payment| !settled_payments.contains(payment))
            .collect();
        payments.sort_unstable();
        payments.dedup();
        payments
    }

    /// Records what an operation handed over. `payments` are the payments a transaction
    /// that is new belongs to; one the wallet handed over before keeps its own.
    fn record(&mut self, new: &[Transaction], refused: bool, payments: &[usize]) {
        for tx in new {
            let txid = tx.compute_txid();
            match self.by_txid.get(&txid).copied() {
                Some(at) => self.handed[at].in_network |= !refused,
                None => {
                    self.by_txid.insert(txid, self.handed.len());
                    self.handed.push(Handed {
                        tx: tx.clone(),
                        payments: payments.to_vec(),
                        in_network: !refused,
                        dismissed: false,
                    });
                }
            }
        }
    }

    /// The rule: a new payment shares an input with every transaction of the unsettled
    /// payments to its address that a node can have.
    fn check_new_payment(&self, tx: &Transaction, unsettled: &[usize]) -> Result<(), String> {
        for other in &self.handed {
            let stands = other.in_network
                && !other.dismissed
                && other
                    .payments
                    .iter()
                    .any(|payment| unsettled.contains(payment));
            if stands && !shares_input(tx, &other.tx) {
                return Err(format!(
                    "{} was handed over and shares no coin with {}, a transaction of an \
                     unsettled payment to the same address",
                    &tx.compute_txid().to_string()[..8],
                    &other.tx.compute_txid().to_string()[..8]
                ));
            }
        }
        Ok(())
    }
}

fn plan(dice: &mut Dice) -> FakeBroadcast {
    match dice.below(10) {
        0 => FakeBroadcast::Lose,
        1 | 2 => FakeBroadcast::AcceptAndLoseReply,
        3 => FakeBroadcast::Reject(Rejection::FeeTooLow),
        _ => FakeBroadcast::Accept,
    }
}

fn no_bug(what: &str, error: &OnchainWalletError) -> Result<(), String> {
    match error {
        OnchainWalletError::Internal { reason } => Err(format!("{what}: internal error: {reason}")),
        _ => Ok(()),
    }
}

/// What a send is asked to do.
#[derive(Clone)]
enum Order {
    Pay {
        to: String,
        sats: u64,
        named: Option<Vec<OnchainOutPoint>>,
    },
    All {
        to: String,
    },
}

impl Order {
    fn to(&self) -> &str {
        match self {
            Order::Pay { to, .. } | Order::All { to } => to,
        }
    }
}

async fn random_order(dice: &mut Dice, wallet: &Arc<OnchainWallet>) -> Order {
    let to = address_of(0x30 + dice.below(2) as u8);
    if dice.one_in(8) {
        return Order::All { to };
    }
    let named = if dice.one_in(3) {
        let coins = spendable(wallet).await;
        let mut named = Vec::new();
        for _ in 0..1 + dice.below(2) {
            if !coins.is_empty() {
                named.push(outpoint(&coins[dice.below(coins.len())]));
            }
        }
        named.dedup_by(|a, b| a.txid == b.txid && a.vout == b.vout);
        (!named.is_empty()).then_some(named)
    } else {
        None
    };
    Order::Pay {
        to,
        sats: 9_000 + 1_000 * dice.below(15) as u64,
        named,
    }
}

async fn send_now(
    wallet: &Arc<OnchainWallet>,
    order: &Order,
    rate: OnchainFeeRate,
) -> Result<OnchainSendResult, OnchainWalletError> {
    // As an app: asked again at the rate a replacement needs.
    at_the_rate_named(rate, |rate| async move {
        match order.clone() {
            Order::Pay { to, sats, named } => {
                wallet.clone().send_to_address(to, sats, rate, named).await
            }
            Order::All { to } => wallet.clone().send_all_to_address(to, rate, None).await,
        }
    })
    .await
}

async fn prepare(
    wallet: &Arc<OnchainWallet>,
    order: &Order,
    rate: OnchainFeeRate,
) -> Result<Arc<PreparedOnchainSend>, OnchainWalletError> {
    at_the_rate_named(rate, |rate| async move {
        match order.clone() {
            Order::Pay { to, sats, named } => {
                wallet
                    .clone()
                    .prepare_send_to_address(to, sats, rate, named)
                    .await
            }
            Order::All { to } => {
                wallet
                    .clone()
                    .prepare_send_all_to_address(to, rate, None)
                    .await
            }
        }
    })
    .await
}

/// One random history. `Err` says which rule broke.
async fn history(seed: u64, steps: usize, log: &mut Vec<String>) -> Result<(), String> {
    let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let mut wallet = funded(dir.path(), &chain, &[60_000; 7]).await;
    let misses = 1 + dice.below(2) as u32;
    let tune = |wallet: &Arc<OnchainWallet>| {
        wallet.set_eviction_grace_for_test(0);
        wallet.set_unknown_dismiss_age_for_test(0);
        wallet.set_misses_before_drop_for_test(misses);
    };
    tune(&wallet);
    let mut model = Model::default();
    let mut held: Vec<(Arc<PreparedOnchainSend>, Order)> = Vec::new();

    // Hands over what `result` of a new payment says, and checks the rule for it.
    macro_rules! settle_payment {
        ($what:expr, $before:expr, $order:expr, $settled:expr, $plan:expr, $result:expr) => {{
            let to = script($order.to());
            let unsettled = model.unsettled_payments(&to, &$settled);
            let new: Vec<Transaction> = chain.broadcasts.lock().unwrap()[$before..].to_vec();
            // What the wallet was told decides: a refusal it was told of leaves the
            // transaction with no node.
            let _ = $plan;
            let refused = matches!(&$result, Ok(OnchainSendResult::Rejected { .. }));
            match &$result {
                Ok(_) => {
                    let payments = if unsettled.is_empty() {
                        model.payments += 1;
                        vec![model.payments]
                    } else {
                        unsettled.clone()
                    };
                    if !refused {
                        for tx in &new {
                            if !model.by_txid.contains_key(&tx.compute_txid()) {
                                model.check_new_payment(tx, &unsettled)?;
                            }
                        }
                    }
                    model.record(&new, refused, &payments);
                }
                Err(error) => {
                    chain.broadcast_plan.lock().unwrap().clear();
                    no_bug($what, error)?;
                    if !new.is_empty() {
                        return Err(format!("{}: handed over and failed with {error:?}", $what));
                    }
                }
            }
        }};
    }

    for step in 0..steps {
        let rows = pending(&wallet).await;
        let any_row = (!rows.is_empty()).then(|| rows[dice.below(rows.len())].clone());
        let any_handed = (!model.handed.is_empty()).then(|| dice.below(model.handed.len()));
        let before = chain.broadcast_count();
        let outcome = plan(&mut dice);
        let rate = rate(1 + dice.below(4) as u64);
        match dice.below(23) {
            0..=3 => {
                let order = random_order(&mut dice, &wallet).await;
                let settled = settled_txids(&wallet).await;
                chain.plan_broadcasts(&[outcome]);
                let result = send_now(&wallet, &order, rate).await;
                log.push(format!("{step} send {outcome:?} -> {result:?}"));
                settle_payment!("send", before, order, settled, outcome, result);
            }
            // A send whose answer is awaited while other calls run.
            4 | 5 => {
                let order = random_order(&mut dice, &wallet).await;
                let settled = settled_txids(&wallet).await;
                let (started, release) = pause_next_broadcast(&chain);
                let first = order.clone();
                let sender = wallet.clone();
                let mut waiting =
                    tokio::spawn(async move { send_now(&sender, &first, rate).await });
                let reached = tokio::task::spawn_blocking(move || started.recv().is_ok());
                let early = tokio::select! {
                    biased;
                    reached = reached => {
                        assert!(reached.unwrap());
                        None
                    }
                    result = &mut waiting => Some(result.unwrap()),
                };
                if let Some(result) = early {
                    // It failed before the network.
                    *chain.broadcast_pause.lock().unwrap() = None;
                    log.push(format!("{step} send (not sent) -> {result:?}"));
                    match result {
                        Err(error) => no_bug("send", &error)?,
                        Ok(_) => return Err("a send ended without a hand-over".into()),
                    }
                    continue;
                }
                // Handed over: until its answer is in, a node may have it.
                let first_tx: Vec<Transaction> =
                    chain.broadcasts.lock().unwrap()[before..].to_vec();
                let first_txid = first_tx[0].compute_txid();
                if !model.by_txid.contains_key(&first_txid) {
                    let unsettled = model.unsettled_payments(&script(order.to()), &settled);
                    let payments = if unsettled.is_empty() {
                        model.payments += 1;
                        vec![model.payments]
                    } else {
                        unsettled.clone()
                    };
                    model.check_new_payment(&first_tx[0], &unsettled)?;
                    model.record(&first_tx, false, &payments);
                }
                log.push(format!(
                    "{step} send to {} awaits its answer: {}",
                    &order.to()[..10],
                    &first_txid.to_string()[..8]
                ));
                // Meanwhile: another payment, or a sync.
                for _ in 0..1 + dice.below(2) {
                    if dice.one_in(3) {
                        let synced = wallet.clone().sync().await;
                        log.push(format!("{step}   meanwhile sync -> {}", synced.is_ok()));
                        continue;
                    }
                    let second = random_order(&mut dice, &wallet).await;
                    let second_settled = settled_txids(&wallet).await;
                    let second_before = chain.broadcast_count();
                    let second_plan = plan(&mut dice);
                    chain.plan_broadcasts(&[second_plan]);
                    let result = send_now(&wallet, &second, rate).await;
                    log.push(format!(
                        "{step}   meanwhile send {second_plan:?} -> {result:?}"
                    ));
                    settle_payment!(
                        "send meanwhile",
                        second_before,
                        second,
                        second_settled,
                        second_plan,
                        result
                    );
                }
                chain.plan_broadcasts(&[outcome]);
                release.send(()).unwrap();
                let result = waiting.await.unwrap();
                log.push(format!("{step} send (awaited) {outcome:?} -> {result:?}"));
                match &result {
                    // Refused and taken back: no node has it.
                    Ok(OnchainSendResult::Rejected { .. }) => {
                        let at = model.by_txid[&first_txid];
                        model.handed[at].in_network = false;
                    }
                    Ok(_) => {}
                    Err(error) => return Err(format!("awaited send failed: {error:?}")),
                }
            }
            6 => {
                let order = random_order(&mut dice, &wallet).await;
                match prepare(&wallet, &order, rate).await {
                    Ok(prepared) => held.push((prepared, order)),
                    Err(error) => no_bug("prepare", &error)?,
                }
            }
            7 | 8 => {
                if held.is_empty() {
                    continue;
                }
                let (prepared, order) = held.remove(dice.below(held.len()));
                if dice.one_in(4) {
                    let _ = prepared.cancel().await;
                    continue;
                }
                let settled = settled_txids(&wallet).await;
                chain.plan_broadcasts(&[outcome]);
                let result = prepared.clone().broadcast().await;
                log.push(format!("{step} prepared {outcome:?} -> {result:?}"));
                settle_payment!("prepared", before, order, settled, outcome, result);
            }
            9 | 10 => {
                let Some(row) = any_row else { continue };
                let original: Txid = row.txid.parse().unwrap();
                let Some(at) = model.by_txid.get(&original).copied() else {
                    continue;
                };
                let payments = model.handed[at].payments.clone();
                chain.plan_broadcasts(&[outcome]);
                let result =
                    at_the_rate_named(super::send::rate(8 + dice.below(40) as u64), |rate| {
                        wallet.clone().bump_fee_by_rbf(row.txid.clone(), rate)
                    })
                    .await;
                log.push(format!(
                    "{step} bump {} {outcome:?} -> {result:?}",
                    &row.txid[..8]
                ));
                let new: Vec<Transaction> = chain.broadcasts.lock().unwrap()[before..].to_vec();
                match &result {
                    Ok(_) => {
                        // A bump spends every coin of what it replaces.
                        for tx in &new {
                            if !inputs(tx).is_superset(&inputs(&model.handed[at].tx)) {
                                return Err("a bump left out a coin of its original".into());
                            }
                        }
                        let refused = matches!(result, Ok(OnchainSendResult::Rejected { .. }));
                        model.record(&new, refused, &payments);
                    }
                    Err(error) => {
                        chain.broadcast_plan.lock().unwrap().clear();
                        no_bug("bump", error)?;
                    }
                }
            }
            11 => {
                let Some(row) = any_row else { continue };
                chain.plan_broadcasts(&[outcome]);
                let result = wallet
                    .clone()
                    .rebroadcast_transaction(row.txid.clone())
                    .await;
                log.push(format!(
                    "{step} rebroadcast {} {outcome:?} -> {result:?}",
                    &row.txid[..8]
                ));
                let new: Vec<Transaction> = chain.broadcasts.lock().unwrap()[before..].to_vec();
                match &result {
                    Ok(answer) => {
                        let refused = matches!(answer, OnchainRebroadcastResult::Refused { .. });
                        model.record(&new, refused, &[]);
                    }
                    Err(error) => {
                        chain.broadcast_plan.lock().unwrap().clear();
                        no_bug("rebroadcast", error)?;
                    }
                }
            }
            12 => {
                let Some(row) = any_row else { continue };
                let listed: HashSet<String> = rows.iter().map(|row| row.txid.clone()).collect();
                let result = wallet
                    .clone()
                    .dismiss_dropped_broadcast(row.txid.clone())
                    .await;
                log.push(format!("{step} dismiss {} -> {result:?}", &row.txid[..8]));
                match result {
                    Ok(()) => {
                        let txid: Txid = row.txid.parse().unwrap();
                        let Some(at) = model.by_txid.get(&txid).copied() else {
                            continue;
                        };
                        // What it took the place of and the app no longer lists goes
                        // with it.
                        let payments = model.handed[at].payments.clone();
                        let dismissed = model.handed[at].tx.clone();
                        for (other_at, other) in model.handed.iter_mut().enumerate() {
                            let earlier = other_at < at
                                && other
                                    .payments
                                    .iter()
                                    .any(|payment| payments.contains(payment))
                                && shares_input(&other.tx, &dismissed)
                                && !listed.contains(&other.tx.compute_txid().to_string());
                            if other_at == at || earlier {
                                other.dismissed = true;
                            }
                        }
                    }
                    Err(error) => no_bug("dismiss", &error)?,
                }
            }
            13..=15 => {
                let synced = wallet.clone().sync().await;
                log.push(format!("{step} sync -> {}", synced.is_ok()));
                if let Err(error) = synced {
                    no_bug("sync", &error)?;
                }
            }
            // The server's mempool loses one.
            16 | 17 => {
                let Some(at) = any_handed else { continue };
                let txid = model.handed[at].tx.compute_txid();
                if !chain.is_confirmed(txid) {
                    chain.drop_tx(txid);
                    log.push(format!("{step} server forgets {}", &txid.to_string()[..8]));
                }
            }
            // Another node relays one back to it.
            18 => {
                let Some(at) = any_handed else { continue };
                if model.handed[at].in_network {
                    let back = chain.relay(&model.handed[at].tx);
                    let txid = model.handed[at].tx.compute_txid().to_string();
                    log.push(format!("{step} server gets {} back: {back}", &txid[..8]));
                }
            }
            // A miner confirms one that was handed over, whatever the server has.
            19 => {
                let Some(at) = any_handed else { continue };
                if model.handed[at].in_network && model.blocks < 3 {
                    let known: Vec<Transaction> = model
                        .handed
                        .iter()
                        .filter(|handed| handed.in_network)
                        .map(|handed| handed.tx.clone())
                        .collect();
                    let mined = chain.mine_tx(&model.handed[at].tx, &known);
                    model.blocks += usize::from(mined);
                    let txid = model.handed[at].tx.compute_txid().to_string();
                    log.push(format!("{step} miner confirms {}: {mined}", &txid[..8]));
                }
            }
            20 => {
                // Nothing is awaited here, so a restart loses no answer.
                held.clear();
                wallet.clone().stop().await.unwrap();
                drop(wallet);
                wallet = open(dir.path(), &chain);
                tune(&wallet);
                log.push(format!("{step} restart"));
            }
            // The last block is replaced by one without its transactions: they are
            // unconfirmed again, and the miner may pick others next time.
            21 => {
                if model.blocks > 0 && dice.one_in(2) {
                    chain.reorg_from(chain.tip());
                    log.push(format!("{step} reorg of the last block"));
                }
            }
            _ => {
                let fee = wallet
                    .clone()
                    .calculate_total_fee(address_of(0x30), 10_000, rate, None)
                    .await;
                if let Err(error) = fee {
                    no_bug("quote", &error)?;
                }
            }
        }
    }

    // In the end at most one transaction of a payment is in a block.
    for payment in 1..=model.payments {
        let confirmed: Vec<String> = model
            .handed
            .iter()
            .filter(|handed| handed.payments.contains(&payment))
            .filter(|handed| !handed.dismissed)
            .map(|handed| handed.tx.compute_txid())
            .filter(|txid| chain.is_confirmed(*txid))
            .map(|txid| txid.to_string()[..8].to_string())
            .collect();
        if confirmed.len() > 1 {
            return Err(format!(
                "payment {payment} was confirmed twice: {confirmed:?}"
            ));
        }
    }
    // And a miner cannot make it two: every two transactions of a payment that a node
    // can have share a coin.
    for (at, one) in model.handed.iter().enumerate() {
        for other in &model.handed[at + 1..] {
            let same = one
                .payments
                .iter()
                .any(|payment| other.payments.contains(payment));
            let both = one.in_network && other.in_network && !one.dismissed && !other.dismissed;
            if same && both && !shares_input(&one.tx, &other.tx) {
                return Err(format!(
                    "{} and {} are one payment and can both confirm",
                    &one.tx.compute_txid().to_string()[..8],
                    &other.tx.compute_txid().to_string()[..8]
                ));
            }
        }
    }
    Ok(())
}

async fn histories(first_seed: u64, count: u64, steps: usize) {
    for seed in first_seed..first_seed + count {
        let mut log = Vec::new();
        if let Err(broken) = history(seed, steps, &mut log).await {
            panic!("seed {seed}: {broken}\n{}", log.join("\n"));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_history_pays_a_payment_twice_1() {
    histories(1, 60, 45).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_history_pays_a_payment_twice_2() {
    histories(1_000, 60, 45).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_history_pays_a_payment_twice_3() {
    histories(2_000, 60, 45).await;
}

/// More histories, for a change to the rule or to what feeds it. Four parts, to run at once.
macro_rules! long_histories {
    ($($name:ident: $first:expr,)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "long: run after a change to how payments are guarded"]
        async fn $name() {
            histories($first, 150, 60).await;
        }
    )*};
}

long_histories! {
    no_history_pays_a_payment_twice_long_1: 10_000,
    no_history_pays_a_payment_twice_long_2: 20_000,
    no_history_pays_a_payment_twice_long_3: 30_000,
    no_history_pays_a_payment_twice_long_4: 40_000,
}
