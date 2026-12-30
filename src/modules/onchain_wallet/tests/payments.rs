//! The rule of the README's "One payment, paid once", on random histories: no payment is
//! paid twice, whatever the server loses, refuses or gets back, whatever a miner
//! confirms, and whenever the app is closed.
//!
//! Each history is checked by two oracles. One goes by what the app can see: a payment is
//! settled while the wallet lists one of its transactions as accepted or confirmed. The
//! other reads the fake server and chain alone: a payment that no server listed for as
//! many syncs as the wallet needs to drop a transaction is one the wallet had every
//! chance to know as unsettled, whatever it lists. A new transaction to an address shares
//! a coin with every transaction of an unsettled payment to it that can still confirm.
//!
//! Three more checks run inside the histories: after quiet syncs the list says what the
//! server has, and a settled payment leaves a new send to its address alone; an app that
//! does what each error says gets its payment out; and at the end no payment has two
//! confirmed transactions and no two of its transactions can both confirm. And after
//! every step the stored events, applied to the list the app had, give the wallet's list.
//!
//! The histories send, name coins, send everything, make children, prepare sends and
//! fee bumps, await answers while other calls run, stop the wallet during a broadcast,
//! fail writes, bump, send again, dismiss, mine up to six deep and reorg.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use bitcoin::{ScriptBuf, Transaction, Txid};

use super::super::errors::OnchainWalletError;
use super::super::types::*;
use super::super::wallet::{OnchainWallet, PreparedOnchainSend};
use super::events::take_events;
use super::send::*;
use super::support::*;

use OnchainAddressType::Taproot;
use OnchainBroadcastRejection as Rejection;

// ── What the histories reach ────────────────────────────────────────────

const NAMES: [&str; 42] = [
    "histories",
    "steps",
    "new_payment_ok",
    "forced_ok (joined an unsettled payment)",
    "forced_ok_versions_checked_A",
    "strict_pairs_checked_B",
    "joined_several_payments",
    "refused_dropped",
    "refused_unsettled",
    "bump_ok",
    "bump_of_follow_up_ok",
    "rebroadcast_ok",
    "dismiss_ok",
    "dismiss_unlisted_ok",
    "cpfp_dest_ok",
    "cpfp_own_ok",
    "restart",
    "restart_with_unsettled_payment",
    "restart_during_broadcast",
    "opened_without_a_type",
    "away_audits",
    "started_away",
    "type_removed",
    "server_changed",
    "awaited_rebroadcast_ok",
    "mined",
    "mined_older_version",
    "reorg",
    "six_deep_dead_versions",
    "failed_commit_ops",
    "insist_runs",
    "insist_dismissals",
    "audits",
    "settled_addresses_quoted",
    "max_versions_of_one_payment",
    "partly_answered_syncs",
    "synced_again_at_once",
    "events_told",
    "events_replaced",
    "events_evicted",
    "event_checks",
    "events_kept_over_a_restart",
];
static COUNTS: [AtomicU64; 42] = [const { AtomicU64::new(0) }; 42];

fn count(name: &str) {
    count_by(name, 1);
}

fn count_by(name: &str, by: u64) {
    let at = NAMES
        .iter()
        .position(|n| n.starts_with(name))
        .unwrap_or_else(|| panic!("no counter {name}"));
    COUNTS[at].fetch_add(by, Ordering::Relaxed);
}

fn count_max(name: &str, value: u64) {
    let at = NAMES.iter().position(|n| n.starts_with(name)).unwrap();
    COUNTS[at].fetch_max(value, Ordering::Relaxed);
}

/// What the histories of this process reached so far.
fn reached() -> String {
    NAMES
        .iter()
        .enumerate()
        .map(|(at, name)| format!("{name} = {}", COUNTS[at].load(Ordering::Relaxed)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn reached_of(name: &str) -> u64 {
    let at = NAMES
        .iter()
        .position(|n| n.starts_with(name))
        .unwrap_or_else(|| panic!("no counter {name}"));
    COUNTS[at].load(Ordering::Relaxed)
}

// ── Dice ────────────────────────────────────────────────────────────────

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

// ── Model ───────────────────────────────────────────────────────────────

struct Handed {
    tx: Transaction,
    payments: Vec<usize>,
    in_network: bool,
    dismissed: bool,
    /// Made as a follow-up or a bump (not the first of its payment).
    follow_up: bool,
    /// The transactions of its payments that the app had dismissed when this one was
    /// made, and the ones the transactions it replaces were free of. It did not have to
    /// share a coin with them, and it does not have to when a server lists one again: a
    /// dismissed transaction can still confirm, which the app was told.
    free_of: HashSet<Txid>,
}

#[derive(Default)]
struct Model {
    handed: Vec<Handed>,
    by_txid: HashMap<Txid, usize>,
    payments: usize,
    /// For the second oracle: per payment, how many counted syncs in a row found no transaction of it
    /// at the server, with none there in between.
    streak: HashMap<usize, u32>,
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

fn short(txid: &Txid) -> String {
    txid.to_string()[..8].to_string()
}

impl Model {
    /// Ground truth: the transaction can never confirm, short of a reorg of six blocks:
    /// a transaction six deep spends one of its coins or a coin of an unconfirmed
    /// ancestor.
    fn dead(&self, tx: &Transaction, chain: &FakeChain) -> bool {
        let tip = chain.tip();
        let txid = tx.compute_txid();
        for input in &tx.input {
            if let Some((spender, height)) = chain.confirmed_spender(input.previous_output) {
                if spender != txid && tip.saturating_sub(height) + 1 >= 6 {
                    return true;
                }
            }
            let parent = input.previous_output.txid;
            if let Some(at) = self.by_txid.get(&parent) {
                if !chain.is_confirmed(parent) && self.dead(&self.handed[*at].tx, chain) {
                    return true;
                }
            }
        }
        false
    }

    fn stands(&self, handed: &Handed, chain: &FakeChain) -> bool {
        handed.in_network && !handed.dismissed && !self.dead(&handed.tx, chain)
    }

    /// The first oracle: the payments to `to` with no settled outcome, by what
    /// the app can see.
    fn unsettled_payments(
        &self,
        to: &ScriptBuf,
        settled: &HashSet<String>,
        chain: &FakeChain,
    ) -> Vec<usize> {
        self.unsettled_payments_without(to, settled, chain, &HashSet::new())
    }

    /// [`Self::unsettled_payments`] as a wallet sees them that no longer knows the
    /// transactions in `forgotten`: they settle nothing and are no version of a payment.
    fn unsettled_payments_without(
        &self,
        to: &ScriptBuf,
        settled: &HashSet<String>,
        chain: &FakeChain,
        forgotten: &HashSet<String>,
    ) -> Vec<usize> {
        let known = |handed: &&Handed| !forgotten.contains(&handed.tx.compute_txid().to_string());
        let settled_payments: HashSet<usize> = self
            .handed
            .iter()
            .filter(known)
            .filter(|handed| settled.contains(&handed.tx.compute_txid().to_string()))
            .flat_map(|handed| handed.payments.iter().copied())
            .collect();
        let mut payments: Vec<usize> = self
            .handed
            .iter()
            .filter(known)
            .filter(|handed| self.stands(handed, chain))
            .filter(|handed| pays(&handed.tx, to))
            .flat_map(|handed| handed.payments.iter().copied())
            .filter(|payment| !settled_payments.contains(payment))
            .collect();
        payments.sort_unstable();
        payments.dedup();
        payments
    }

    fn record(&mut self, new: &[Transaction], refused: bool, payments: &[usize], follow_up: bool) {
        for tx in new {
            let txid = tx.compute_txid();
            match self.by_txid.get(&txid).copied() {
                Some(at) => self.handed[at].in_network |= !refused,
                None => {
                    let mut free_of: HashSet<Txid> = self
                        .handed
                        .iter()
                        .filter(|handed| handed.dismissed)
                        .filter(|handed| handed.payments.iter().any(|at| payments.contains(at)))
                        .map(|handed| handed.tx.compute_txid())
                        .collect();
                    for replaced in &self.handed {
                        if shares_input(tx, &replaced.tx) {
                            free_of.extend(replaced.free_of.iter().copied());
                        }
                    }
                    // The other way round too: what did not have to share a coin with a
                    // transaction that was dismissed, and that a server listed again, does
                    // not have to share one with its fee bump.
                    let replaced: Vec<Txid> = self
                        .handed
                        .iter()
                        .filter(|handed| shares_input(tx, &handed.tx))
                        .map(|handed| handed.tx.compute_txid())
                        .collect();
                    for other in &mut self.handed {
                        if replaced.iter().any(|txid| other.free_of.contains(txid)) {
                            other.free_of.insert(txid);
                        }
                    }
                    self.by_txid.insert(txid, self.handed.len());
                    self.handed.push(Handed {
                        tx: tx.clone(),
                        payments: payments.to_vec(),
                        in_network: !refused,
                        dismissed: false,
                        follow_up,
                        free_of,
                    });
                }
            }
        }
        for payment in payments {
            let versions = self
                .handed
                .iter()
                .filter(|handed| handed.payments.contains(payment))
                .count();
            count_max("max_versions_of_one_payment", versions as u64);
        }
    }

    fn check_new_payment(
        &self,
        tx: &Transaction,
        unsettled: &[usize],
        chain: &FakeChain,
    ) -> Result<u64, String> {
        let mut checked = 0;
        for other in &self.handed {
            let stands = self.stands(other, chain)
                && other
                    .payments
                    .iter()
                    .any(|payment| unsettled.contains(payment));
            if stands {
                checked += 1;
            }
            if stands && !shares_input(tx, &other.tx) {
                return Err(format!(
                    "by the wallet's list: {} was handed over and shares no coin with {}, a transaction \
                     of an unsettled payment to the same address",
                    short(&tx.compute_txid()),
                    short(&other.tx.compute_txid())
                ));
            }
        }
        Ok(checked)
    }

    /// The second oracle, read from the server alone. A payment to `to` that no server listed for
    /// `needed` counted syncs in a row is one the wallet had every chance to know as
    /// unsettled, whatever it lists.
    fn strict_check(
        &self,
        tx: &Transaction,
        to: &ScriptBuf,
        needed: u32,
        chain: &FakeChain,
    ) -> Result<u64, String> {
        let mut checked = 0;
        for payment in 1..=self.payments {
            if self.streak.get(&payment).copied().unwrap_or(0) < needed {
                continue;
            }
            let versions: Vec<&Handed> = self
                .handed
                .iter()
                .filter(|handed| handed.payments.contains(&payment))
                .collect();
            if !versions.iter().any(|handed| pays(&handed.tx, to)) {
                continue;
            }
            // A dismissed version takes the payment's earlier ones with it; go by what
            // stands.
            for other in versions {
                if !self.stands(other, chain) {
                    continue;
                }
                checked += 1;
                if !shares_input(tx, &other.tx) {
                    return Err(format!(
                        "by the server alone: {} was handed over and shares no coin with {}, of payment \
                         {payment} to the same address that no server listed for {needed} \
                         syncs",
                        short(&tx.compute_txid()),
                        short(&other.tx.compute_txid())
                    ));
                }
            }
        }
        Ok(checked)
    }

    fn live_payments(&self, chain: &FakeChain) -> HashSet<usize> {
        self.handed
            .iter()
            .filter(|handed| chain.has_tx(handed.tx.compute_txid()))
            .flat_map(|handed| handed.payments.iter().copied())
            .collect()
    }

    fn update_liveness(&mut self, chain: &FakeChain) {
        for payment in self.live_payments(chain) {
            self.streak.insert(payment, 0);
        }
    }

    fn on_counted_sync(&mut self, chain: &FakeChain) {
        let live = self.live_payments(chain);
        for payment in 1..=self.payments {
            if live.contains(&payment) {
                self.streak.insert(payment, 0);
            } else {
                *self.streak.entry(payment).or_insert(0) += 1;
            }
        }
    }

    /// The app dismissed `txid`. The other transactions of its payment on its coins
    /// that the app does not list go with it, later ones too, except one the wallet knew
    /// to be in a block (`confirmed`): that one is the payment, whatever the app gave up. One a
    /// block confirmed since the wallet's last sync goes too: the wallet cannot know.
    fn dismiss(&mut self, txid: Txid, listed: &HashSet<String>, confirmed: &HashSet<String>) {
        let Some(at) = self.by_txid.get(&txid).copied() else {
            return;
        };
        let payments = self.handed[at].payments.clone();
        let dismissed = self.handed[at].tx.clone();
        for (other_at, other) in self.handed.iter_mut().enumerate() {
            let beside = other_at != at
                && other
                    .payments
                    .iter()
                    .any(|payment| payments.contains(payment))
                && shares_input(&other.tx, &dismissed)
                && !listed.contains(&other.tx.compute_txid().to_string())
                && !confirmed.contains(&other.tx.compute_txid().to_string());
            if other_at == at || beside {
                other.dismissed = true;
            }
        }
    }
}

/// Whether one of the two was made while the app had dismissed the other.
fn free(one: &Handed, other: &Handed) -> bool {
    one.free_of.contains(&other.tx.compute_txid()) || other.free_of.contains(&one.tx.compute_txid())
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
        OnchainWalletError::Internal { .. }
        | OnchainWalletError::SigningFailed
        | OnchainWalletError::TransactionVerificationFailed { .. } => {
            Err(format!("{what}: bug-class error: {error:?}"))
        }
        _ => Ok(()),
    }
}

#[derive(Clone, Debug)]
enum Order {
    Pay {
        to: String,
        sats: u64,
        named: Option<Vec<OnchainOutPoint>>,
    },
    All {
        to: String,
        named: Option<Vec<OnchainOutPoint>>,
    },
    Child {
        to: String,
        parent: String,
    },
}

impl Order {
    fn to(&self) -> &str {
        match self {
            Order::Pay { to, .. } | Order::All { to, .. } | Order::Child { to, .. } => to,
        }
    }
}

enum HeldKind {
    New(Order),
    Bump(Txid),
}

#[derive(Clone, Copy)]
struct Options {
    /// Counted syncs without a listing after which oracle B holds the wallet to the rule,
    /// on top of the wallet's own misses.
    strict_margin: u32,
    steps: usize,
    audit: bool,
    /// The list and a new send are also checked while the Taproot type is away, and one
    /// history in three starts with it away. Off for the kept seeds, whose histories
    /// would not be the ones that found something otherwise.
    away: bool,
    /// Some syncs get an answer to only their first lookups, and some are followed by
    /// another within the minute. Off for the kept seeds, like `away`.
    rough: bool,
}

struct Run {
    seed: u64,
    /// What a sync found wrong, for the step it ran in to fail with.
    broken: Option<String>,
    /// How many times the server was changed.
    server: u32,
    dice: Dice,
    /// Decides the rough syncs, apart from what the history does.
    rough: Dice,
    dir: tempfile::TempDir,
    chain: Arc<FakeChain>,
    wallet: Arc<OnchainWallet>,
    model: Model,
    held: Vec<(Arc<PreparedOnchainSend>, HeldKind)>,
    log: Vec<String>,
    misses: u32,
    options: Options,
    blocks: usize,
    funded_tip: u32,
    /// The list an app has that only applied the wallet's events: each transaction with
    /// the height it is confirmed at.
    told: HashMap<String, Option<u32>>,
    /// The Taproot type is off the monitored ones.
    away: bool,
}

impl Run {
    /// The transactions the wallet's stored rows know to be in a block.
    fn known_confirmed(&self) -> HashSet<String> {
        self.wallet
            .store_for_test()
            .query_for_test(
                "SELECT COALESCE(group_concat(txid, ','), '') FROM broadcasts \
                 WHERE state = 'confirmed'",
            )
            .split(',')
            .filter(|txid| !txid.is_empty())
            .map(str::to_string)
            .collect()
    }

    fn tune(&self) {
        // The same transactions each time the history runs.
        self.wallet.set_change_place_for_test(self.seed);
        self.wallet.set_eviction_grace_for_test(0);
        self.wallet.set_unknown_dismiss_age_for_test(0);
        self.wallet.set_misses_before_drop_for_test(self.misses);
    }

    fn needed(&self) -> u32 {
        self.misses + self.options.strict_margin
    }

    /// The wallet's list, as the app reads it after every call.
    ///
    /// A transaction the app dismissed is listed again once a server lists it or it is in
    /// a block. The app sees it there, so it is one of its payment's transactions again.
    async fn see_list(&mut self) -> Vec<OnchainPendingBroadcast> {
        let rows = pending(&self.wallet).await;
        for row in &rows {
            let listed = row.txid.parse::<Txid>().ok();
            if let Some(at) = listed.and_then(|txid| self.model.by_txid.get(&txid).copied()) {
                self.model.handed[at].dismissed = false;
            }
        }
        rows
    }

    /// What the app sees as settled: the transactions listed as accepted or confirmed.
    async fn visible_settled(&mut self) -> HashSet<String> {
        let mut settled: HashSet<String> = self
            .see_list()
            .await
            .into_iter()
            .filter(|row| row.state == OnchainBroadcastState::Accepted)
            .map(|row| row.txid)
            .collect();
        let transactions = self.wallet.clone().list_transactions().await.unwrap();
        settled.extend(
            transactions
                .into_iter()
                .filter(|tx| tx.is_confirmed)
                .map(|tx| tx.txid),
        );
        settled
    }

    fn new_since(&self, before: usize) -> Vec<Transaction> {
        self.chain.broadcasts.lock().unwrap()[before..].to_vec()
    }

    /// The app's list in the order the transactions were handed over. The wallet's own
    /// order goes by the second each was made in, which differs from run to run, and a
    /// seed has to pick the same transaction each time.
    async fn rows(&self) -> Vec<OnchainPendingBroadcast> {
        let mut rows = pending(&self.wallet).await;
        rows.sort_by_key(|row| {
            let at = row
                .txid
                .parse::<Txid>()
                .ok()
                .and_then(|txid| self.model.by_txid.get(&txid).copied());
            (at.unwrap_or(usize::MAX), row.txid.clone())
        });
        rows
    }

    /// The coins and the unconfirmed transactions, in an order that is the same in
    /// every run.
    async fn coins(&self) -> Vec<OnchainWalletUtxo> {
        let mut coins = spendable(&self.wallet).await;
        coins.sort_by_key(|coin| (coin.txid.clone(), coin.vout));
        coins
    }

    async fn unconfirmed(&self) -> Vec<String> {
        let transactions = self.wallet.clone().list_transactions().await.unwrap();
        let mut unconfirmed: Vec<String> = transactions
            .into_iter()
            .filter(|tx| !tx.is_confirmed)
            .map(|tx| tx.txid)
            .collect();
        unconfirmed.sort();
        unconfirmed
    }

    /// Opens the store again. The app's configuration has the native segwit type only, so
    /// the wallet opens without the Taproot account: with `apart` it stays unloaded for a
    /// while first, and it is loaded again before the history goes on.
    async fn reopen(&mut self, step: usize, apart: bool) {
        // The same accounts as before the restart: the events go on where they were, and
        // what the app applied before must still give the list afterwards.
        let same_accounts = !apart && !self.away;
        let mut config = config(OnchainAddressType::NativeSegwit);
        if same_accounts {
            config.address_types_to_monitor = vec![Taproot];
        }
        let opened = open_with(
            self.dir.path(),
            &self.chain,
            MNEMONIC,
            bitcoin::Network::Regtest,
            config,
        )
        .unwrap();
        let old = std::mem::replace(&mut self.wallet, opened);
        drop(old);
        self.tune();
        self.model.streak.clear();
        if same_accounts {
            count("events_kept_over_a_restart");
            return;
        }
        self.start_events_over().await;
        if apart {
            count("opened_without_a_type");
            self.unloaded(step).await;
            self.load().await;
            self.sync(true, "loaded").await;
        } else {
            self.load().await;
        }
    }

    async fn load(&mut self) {
        self.wallet
            .clone()
            .add_address_type_to_monitor(Taproot)
            .await
            .unwrap();
        self.away = false;
        self.start_events_over().await;
    }

    async fn wallet_list(&self) -> HashMap<String, Option<u32>> {
        let listed = self.wallet.clone().list_transactions().await;
        listed
            .unwrap_or_default()
            .into_iter()
            .map(|tx| (tx.txid, tx.confirmation_height))
            .collect()
    }

    /// The accounts the app sees changed, which changes the list and tells nothing: the
    /// app reads the list again.
    async fn start_events_over(&mut self) {
        if self.wallet.clone().list_pending_events(1).await.is_ok() {
            take_events(&self.wallet).await;
        }
        self.told = self.wallet_list().await;
    }

    /// Applies the events stored since the last step. When nothing waits for a write or
    /// an answer, the result is the wallet's list.
    async fn check_events(&mut self) -> Result<(), String> {
        if self.wallet.clone().list_pending_events(1).await.is_err() {
            return Ok(());
        }
        for event in take_events(&self.wallet).await {
            count("events_told");
            match event.kind {
                OnchainWalletEventKind::Received { .. } => {
                    self.told.insert(event.txid, None);
                }
                OnchainWalletEventKind::Confirmed { block_height, .. } => {
                    self.told.insert(event.txid, Some(block_height));
                }
                OnchainWalletEventKind::Reorged => {
                    if self.told.insert(event.txid.clone(), None).is_none() {
                        return Err(format!("reorged {} was never told", event.txid));
                    }
                }
                OnchainWalletEventKind::Replaced { conflicts } => {
                    count("events_replaced");
                    if let Some(missing) = conflicts.iter().find(|c| !self.told.contains_key(*c)) {
                        return Err(format!("{} replaced by untold {missing}", event.txid));
                    }
                    self.told.remove(&event.txid);
                }
                OnchainWalletEventKind::Evicted => {
                    count("events_evicted");
                    self.told.remove(&event.txid);
                }
            }
        }
        if self.wallet.events_wait_for_test() {
            return Ok(());
        }
        count("event_checks");
        let listed = self.wallet_list().await;
        if listed != self.told {
            let differ = |a: &HashMap<String, Option<u32>>, b: &HashMap<String, Option<u32>>| {
                let mut lines: Vec<String> = a
                    .iter()
                    .filter(|(txid, height)| b.get(*txid) != Some(height))
                    .map(|(txid, height)| format!("{}:{height:?}", &txid[..8]))
                    .collect();
                lines.sort();
                lines.join(" ")
            };
            return Err(format!(
                "the events do not give the list: listed [{}], told [{}]",
                differ(&listed, &self.told),
                differ(&self.told, &listed)
            ));
        }
        Ok(())
    }

    /// While no loaded account knows the Taproot transactions: the server loses some,
    /// gets some back, a miner confirms one, and syncs settle their rows from what the
    /// server says. Nothing is sent meanwhile. The account comes back with what it knew
    /// when it was unloaded, and the one sync that follows puts it right.
    async fn unloaded(&mut self, step: usize) {
        for _ in 0..1 + self.dice.below(3) {
            let any =
                (!self.model.handed.is_empty()).then(|| self.dice.below(self.model.handed.len()));
            match (self.dice.below(5), any) {
                (0, Some(at)) => {
                    let txid = self.model.handed[at].tx.compute_txid();
                    if !self.chain.is_confirmed(txid) {
                        self.chain.drop_tx(txid);
                        self.log.push(format!(
                            "{step}   unloaded: server forgets {}",
                            short(&txid)
                        ));
                    }
                }
                (1, Some(at)) if self.model.handed[at].in_network => {
                    let back = self.chain.relay(&self.model.handed[at].tx);
                    self.log.push(format!(
                        "{step}   unloaded: server gets {} back: {back}",
                        short(&self.model.handed[at].tx.compute_txid())
                    ));
                }
                (2, Some(at)) if self.model.handed[at].in_network && self.blocks < 14 => {
                    let known: Vec<Transaction> = self
                        .model
                        .handed
                        .iter()
                        .filter(|handed| handed.in_network)
                        .map(|handed| handed.tx.clone())
                        .collect();
                    let tx = self.model.handed[at].tx.clone();
                    let mined = self.chain.mine_tx(&tx, &known);
                    self.blocks += usize::from(mined);
                    self.log.push(format!(
                        "{step}   unloaded: miner confirms {}: {mined}",
                        short(&tx.compute_txid())
                    ));
                }
                (3, _) => {
                    let unconfirmed: Vec<Txid> = self
                        .model
                        .handed
                        .iter()
                        .map(|handed| handed.tx.compute_txid())
                        .filter(|txid| !self.chain.is_confirmed(*txid))
                        .collect();
                    for txid in unconfirmed {
                        self.chain.drop_tx(txid);
                    }
                    self.log
                        .push(format!("{step}   unloaded: server forgets everything"));
                }
                _ => {}
            }
            self.model.update_liveness(&self.chain);
            self.sync(true, "unloaded").await;
        }
        if self.options.away && self.broken.is_none() {
            if let Err(broken) = Box::pin(self.audit(true)).await {
                self.broken = Some(format!("while the type is away: {broken}"));
            }
        }
    }

    async fn random_order(&mut self) -> Order {
        let to = address_of(0x30 + self.dice.below(2) as u8);
        let coins = self.coins().await;
        let mut named = None;
        if self.dice.one_in(3) && !coins.is_empty() {
            let mut picked = Vec::new();
            for _ in 0..1 + self.dice.below(3) {
                picked.push(outpoint(&coins[self.dice.below(coins.len())]));
            }
            picked.sort_by(|a, b| (a.txid.clone(), a.vout).cmp(&(b.txid.clone(), b.vout)));
            picked.dedup_by(|a, b| a.txid == b.txid && a.vout == b.vout);
            named = Some(picked);
        }
        if self.dice.one_in(8) {
            return Order::All { to, named };
        }
        if self.dice.one_in(12) {
            let unconfirmed = self.unconfirmed().await;
            if !unconfirmed.is_empty() {
                let parent = unconfirmed[self.dice.below(unconfirmed.len())].clone();
                return Order::Child { to, parent };
            }
        }
        Order::Pay {
            to,
            sats: 9_000 + 1_000 * self.dice.below(30) as u64,
            named,
        }
    }

    /// Records what a new payment handed over and checks both oracles.
    fn settle_new(
        &mut self,
        what: &str,
        before: usize,
        to: &str,
        settled: &HashSet<String>,
        plan: FakeBroadcast,
        result: &Result<OnchainSendResult, OnchainWalletError>,
    ) -> Result<(), String> {
        let to = script(to);
        // What the server holds may have changed inside this step.
        self.model.update_liveness(&self.chain);
        let unsettled = self.model.unsettled_payments(&to, settled, &self.chain);
        let new = self.new_since(before);
        match result {
            Ok(outcome) => {
                let refused = matches!(outcome, OnchainSendResult::Rejected { .. });
                if refused
                    && matches!(
                        plan,
                        FakeBroadcast::Lose | FakeBroadcast::AcceptAndLoseReply
                    )
                {
                    return Err(format!(
                        "{what}: reported Rejected, but the server was to {plan:?}"
                    ));
                }
                if new.is_empty() {
                    return Err(format!("{what}: Ok without a hand-over"));
                }
                let payments = if unsettled.is_empty() {
                    self.model.payments += 1;
                    vec![self.model.payments]
                } else {
                    unsettled.clone()
                };
                if !refused {
                    for tx in &new {
                        if self.model.by_txid.contains_key(&tx.compute_txid()) {
                            continue;
                        }
                        let checked = self.model.check_new_payment(tx, &unsettled, &self.chain)?;
                        let strict =
                            self.model
                                .strict_check(tx, &to, self.needed(), &self.chain)?;
                        count("new_payment_ok");
                        count_by("strict_pairs_checked_B", strict);
                        if !unsettled.is_empty() {
                            count("forced_ok");
                            count_by("forced_ok_versions_checked_A", checked);
                            if unsettled.len() > 1 {
                                count("joined_several_payments");
                            }
                        }
                    }
                }
                self.model
                    .record(&new, refused, &payments, !unsettled.is_empty());
            }
            Err(error) => {
                self.chain.broadcast_plan.lock().unwrap().clear();
                no_bug(what, error)?;
                match error {
                    OnchainWalletError::DroppedBroadcastPaysAddress { .. } => {
                        count("refused_dropped")
                    }
                    OnchainWalletError::UnsettledBroadcastPaysAddress { .. } => {
                        count("refused_unsettled")
                    }
                    _ => {}
                }
                if !new.is_empty() {
                    return Err(format!("{what}: handed over and failed with {error:?}"));
                }
            }
        }
        Ok(())
    }

    async fn send_now(
        wallet: &Arc<OnchainWallet>,
        order: &Order,
        rate: OnchainFeeRate,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        match order.clone() {
            Order::Pay { to, sats, named } => {
                at_the_rate_named(rate, |rate| {
                    wallet
                        .clone()
                        .send_to_address(to.clone(), sats, rate, named.clone())
                })
                .await
            }
            Order::All { to, named } => {
                at_the_rate_named(rate, |rate| {
                    wallet
                        .clone()
                        .send_all_to_address(to.clone(), rate, named.clone())
                })
                .await
            }
            Order::Child { to, parent } => {
                at_the_rate_named(rate, |rate| {
                    wallet
                        .clone()
                        .accelerate_by_cpfp(parent.clone(), Some(rate), Some(to.clone()))
                })
                .await
            }
        }
    }

    async fn prepare(
        wallet: &Arc<OnchainWallet>,
        order: &Order,
        rate: OnchainFeeRate,
    ) -> Result<Arc<PreparedOnchainSend>, OnchainWalletError> {
        match order.clone() {
            Order::Pay { to, sats, named } => {
                at_the_rate_named(rate, |rate| {
                    wallet
                        .clone()
                        .prepare_send_to_address(to.clone(), sats, rate, named.clone())
                })
                .await
            }
            Order::All { to, named } => {
                at_the_rate_named(rate, |rate| {
                    wallet
                        .clone()
                        .prepare_send_all_to_address(to.clone(), rate, named.clone())
                })
                .await
            }
            Order::Child { to, parent } => {
                at_the_rate_named(rate, |rate| {
                    wallet.clone().prepare_accelerate_by_cpfp(
                        parent.clone(),
                        Some(rate),
                        Some(to.clone()),
                    )
                })
                .await
            }
        }
    }

    /// A sync. One that counts for the second oracle comes a minute after the one before:
    /// the wallet takes two misses of a transaction only that far apart.
    async fn sync(&mut self, counted: bool, note: &str) -> bool {
        if counted {
            self.wallet.age_misses_for_test(60);
        }
        // Not the syncs a check waits on: those have to be answered in full.
        let rough = self.options.rough
            && counted
            && !matches!(note, "audit" | "insist" | "loaded")
            && self.rough.one_in(3);
        let answered = rough.then(|| self.rough.below(4));
        *self.chain.lookups_before_failure.lock().unwrap() = answered;
        self.chain.lookups.lock().unwrap().clear();
        let before = self.wallet.counted_for_test();
        let synced = self.wallet.clone().sync().await;
        *self.chain.lookups_before_failure.lock().unwrap() = None;
        let asked = self.chain.lookups.lock().unwrap().len();
        let partial = answered.is_some_and(|answered| asked > answered);
        self.log
            .push(format!("   {note} sync -> {}", synced.is_ok()));
        if partial {
            count("partly_answered_syncs");
            self.log.push(format!(
                "     only {answered:?} of its lookups were answered"
            ));
        }
        // A sync brings no transaction into the wallet that the server does not have: one
        // that counts again because its replacement was dropped is taken out in the same
        // sync. While a send waits for its answer, that send's transaction may come in.
        // One that a turned-off account counted all along was in the wallet before: it can
        // come into the list when what stood in front of it in the other accounts is lost.
        if synced.is_ok() && note != "meanwhile" && self.broken.is_none() {
            for txid in listed(&self.wallet).await {
                let Ok(parsed) = txid.parse::<Txid>() else {
                    continue;
                };
                let on_server = self.chain.has_tx(parsed) || self.chain.is_confirmed(parsed);
                if !before.contains(&parsed)
                    && self.model.by_txid.contains_key(&parsed)
                    && !on_server
                {
                    self.broken = Some(format!(
                        "SYNC: the {note} sync brought {} into the wallet, which the server \
                         does not have",
                        short(&parsed)
                    ));
                }
            }
        }
        self.see_list().await;
        self.model.update_liveness(&self.chain);
        // One that did not hear of every transaction is no chance to know of a loss.
        if synced.is_ok() && counted && !partial {
            self.model.on_counted_sync(&self.chain);
            if self.options.rough && self.broken.is_none() && self.rough.one_in(4) {
                self.sync_again_at_once(note).await;
            }
        }
        synced.is_ok()
    }

    /// A second sync within the minute, with nothing changed at the server, is no second
    /// miss: it drops nothing but what the wallet did not count and spends from a
    /// transaction the server lacks, which goes out with that one.
    async fn sync_again_at_once(&mut self, note: &str) {
        let dropped = |rows: Vec<OnchainPendingBroadcast>| -> HashSet<String> {
            rows.into_iter()
                .filter(|row| row.state == OnchainBroadcastState::Dropped)
                .map(|row| row.txid)
                .collect()
        };
        let before = dropped(self.see_list().await);
        let counted: HashSet<String> = listed(&self.wallet).await.into_iter().collect();
        if self.wallet.clone().sync().await.is_err() {
            return;
        }
        count("synced_again_at_once");
        let after = dropped(self.see_list().await);
        for txid in after.difference(&before) {
            let parsed: Txid = txid.parse().unwrap();
            let orphan = self.model.by_txid.get(&parsed).is_some_and(|at| {
                inputs(&self.model.handed[*at].tx)
                    .iter()
                    .map(|spent| spent.txid)
                    .any(|parent| {
                        self.model.by_txid.contains_key(&parent)
                            && !self.chain.has_tx(parent)
                            && !self.chain.is_confirmed(parent)
                    })
            });
            // One the wallet counted frees its coins when it is dropped: never this early.
            if !orphan || counted.contains(txid) {
                self.broken = Some(format!(
                    "SYNC: a second sync right after the {note} sync dropped {}",
                    short(&parsed)
                ));
            }
        }
    }

    /// A bump's outcome: it spends every coin of its original and joins its payments.
    fn settle_bump(
        &mut self,
        before: usize,
        original: Txid,
        plan: FakeBroadcast,
        result: &Result<OnchainSendResult, OnchainWalletError>,
    ) -> Result<(), String> {
        let new = self.new_since(before);
        match result {
            Ok(outcome) => {
                let Some(at) = self.model.by_txid.get(&original).copied() else {
                    return Err("a bump of a transaction the model never saw".into());
                };
                let refused = matches!(outcome, OnchainSendResult::Rejected { .. });
                if refused
                    && matches!(
                        plan,
                        FakeBroadcast::Lose | FakeBroadcast::AcceptAndLoseReply
                    )
                {
                    return Err(format!(
                        "bump: reported Rejected, but the server was to {plan:?}"
                    ));
                }
                for tx in &new {
                    if !inputs(tx).is_superset(&inputs(&self.model.handed[at].tx)) {
                        return Err("a bump left out a coin of its original".into());
                    }
                    for (vout, output) in self.model.handed[at].tx.output.iter().enumerate() {
                        let external = [script(&address_of(0x30)), script(&address_of(0x31))]
                            .contains(&output.script_pubkey);
                        if external && !pays(tx, &output.script_pubkey) {
                            return Err(format!("a bump dropped the payment output {vout}"));
                        }
                    }
                }
                let payments = self.model.handed[at].payments.clone();
                if !refused {
                    count("bump_ok");
                    if self.model.handed[at].follow_up {
                        count("bump_of_follow_up_ok");
                    }
                }
                self.model.record(&new, refused, &payments, true);
            }
            Err(error) => {
                self.chain.broadcast_plan.lock().unwrap().clear();
                no_bug("bump", error)?;
                if !new.is_empty() {
                    return Err(format!("bump: handed over and failed with {error:?}"));
                }
            }
        }
        Ok(())
    }

    /// The reporting check: after quiet syncs the wallet's list says what the server has.
    /// With `away` the Taproot type is hidden, and `list_transactions` leaves out what only
    /// that account sees.
    async fn audit(&mut self, away: bool) -> Result<(), String> {
        for _ in 0..self.misses + 2 {
            if !self.sync(true, "audit").await {
                return Ok(());
            }
        }
        count("audits");
        let rows = pending(&self.wallet).await;
        for row in &rows {
            let txid: Txid = row.txid.parse().unwrap();
            let live = self.chain.has_tx(txid);
            match row.state {
                OnchainBroadcastState::Accepted if !live => {
                    return Err(format!(
                        "AUDIT: {} is listed Accepted after quiet syncs and the server does \
                         not have it",
                        short(&txid)
                    ));
                }
                OnchainBroadcastState::Dropped if live => {
                    return Err(format!(
                        "AUDIT: {} is listed Dropped after quiet syncs and the server has it",
                        short(&txid)
                    ));
                }
                OnchainBroadcastState::Unknown => {
                    return Err(format!(
                        "AUDIT: {} is still Unknown after quiet syncs (server has it: {live})",
                        short(&txid)
                    ));
                }
                _ => {}
            }
        }
        // A payment the wallet lists as settled leaves a new send to its address alone.
        //
        // The wallet deletes the row of a transaction that is six blocks deep, and with it
        // what it knew of the payment: a later transaction of that payment which does not
        // share a coin with it (made after the app dismissed it, before it confirmed after
        // all) is a payment with no settled outcome again, and guards its address until
        // it is done with too. So a transaction that deep settles nothing here.
        let settled = self.visible_settled().await;
        let tip = self.chain.tip();
        let forgotten: HashSet<String> = self
            .model
            .handed
            .iter()
            .map(|handed| handed.tx.compute_txid())
            .filter(|txid| {
                self.chain
                    .confirmed_height(*txid)
                    .is_some_and(|height| tip.saturating_sub(height) + 1 >= 6)
            })
            .map(|txid| txid.to_string())
            .collect();
        for byte in [0x30, 0x31] {
            let to = address_of(byte);
            if !self
                .model
                .unsettled_payments_without(&script(&to), &settled, &self.chain, &forgotten)
                .is_empty()
            {
                continue;
            }
            count("settled_addresses_quoted");
            let quote = self
                .wallet
                .clone()
                .calculate_total_fee(to, 9_000, rate(1), None)
                .await;
            if let Err(
                error @ (OnchainWalletError::DroppedBroadcastPaysAddress { .. }
                | OnchainWalletError::UnsettledBroadcastPaysAddress { .. }),
            ) = quote
            {
                return Err(format!(
                    "AUDIT: every payment to an address is settled and a new send to it is \
                     refused with {error:?}"
                ));
            }
        }
        let listed: HashMap<String, OnchainBroadcastState> = rows
            .iter()
            .map(|row| (row.txid.clone(), row.state))
            .collect();
        let transactions = self.wallet.clone().list_transactions().await.unwrap();
        for handed in &self.model.handed {
            let txid = handed.tx.compute_txid();
            let id = txid.to_string();
            if self.chain.is_confirmed(txid) {
                if !away
                    && !transactions
                        .iter()
                        .any(|tx| tx.txid == id && tx.is_confirmed)
                {
                    return Err(format!(
                        "AUDIT: {} is confirmed and the wallet does not list it confirmed",
                        short(&txid)
                    ));
                }
            } else if self.chain.has_tx(txid) && !handed.dismissed {
                if listed.get(&id) != Some(&OnchainBroadcastState::Accepted) {
                    return Err(format!(
                        "AUDIT: the server has {} in its mempool and the wallet lists it as \
                         {:?}",
                        short(&txid),
                        listed.get(&id)
                    ));
                }
                if !away && !transactions.iter().any(|tx| tx.txid == id) {
                    return Err(format!(
                        "AUDIT: the server has {} in its mempool and list_transactions lacks it",
                        short(&txid)
                    ));
                }
            }
        }
        if away {
            count("away_audits");
        }
        Ok(())
    }

    /// The liveness check: an app that does what each error says gets its payment out.
    async fn insist(&mut self, rate: OnchainFeeRate) -> Result<(), String> {
        count("insist_runs");
        let to = address_of(0x30 + self.dice.below(2) as u8);
        let mut last_unsettled: Option<(String, u32)> = None;
        for round in 0..24 {
            let settled = self.visible_settled().await;
            let before = self.chain.broadcast_count();
            self.chain.plan_broadcasts(&[FakeBroadcast::Accept]);
            let result = at_the_rate_named(rate, |rate| {
                self.wallet
                    .clone()
                    .send_to_address(to.clone(), 9_000, rate, None)
            })
            .await;
            self.log.push(format!("   insist {round} -> {result:?}"));
            self.settle_new(
                "insist",
                before,
                &to,
                &settled,
                FakeBroadcast::Accept,
                &result,
            )?;
            self.model.update_liveness(&self.chain);
            match result {
                Ok(_) => return Ok(()),
                Err(OnchainWalletError::DroppedBroadcastPaysAddress { txid }) => {
                    let listed: HashSet<String> = pending(&self.wallet)
                        .await
                        .into_iter()
                        .map(|row| row.txid)
                        .collect();
                    let confirmed = self.known_confirmed();
                    let dismissed = self
                        .wallet
                        .clone()
                        .dismiss_dropped_broadcast(txid.clone())
                        .await;
                    if let Err(error) = dismissed {
                        return Err(format!(
                            "LIVENESS: DroppedBroadcastPaysAddress names {} (listed: {}), and \
                             dismissing it fails with {error:?}",
                            &txid[..8],
                            listed.contains(&txid)
                        ));
                    }
                    count("insist_dismissals");
                    self.model
                        .dismiss(txid.parse().unwrap(), &listed, &confirmed);
                }
                Err(OnchainWalletError::UnsettledBroadcastPaysAddress { txid }) => {
                    let times = match &last_unsettled {
                        Some((last, times)) if *last == txid => times + 1,
                        _ => 1,
                    };
                    if times >= 3 {
                        return Err(format!(
                            "LIVENESS: UnsettledBroadcastPaysAddress names {} again after {} \
                             rounds of syncs",
                            &txid[..8],
                            times - 1
                        ));
                    }
                    last_unsettled = Some((txid, times));
                    for _ in 0..self.misses + 1 {
                        self.sync(true, "insist").await;
                    }
                }
                Err(_) => return Ok(()),
            }
        }
        Err("LIVENESS: 24 rounds of doing what the errors say did not get a payment out".into())
    }

    async fn step(&mut self, step: usize) -> Result<(), String> {
        let rows = self.rows().await;
        let any_row = (!rows.is_empty()).then(|| rows[self.dice.below(rows.len())].clone());
        let any_handed =
            (!self.model.handed.is_empty()).then(|| self.dice.below(self.model.handed.len()));
        let before = self.chain.broadcast_count();
        let outcome = plan(&mut self.dice);
        let rate = rate(1 + self.dice.below(4) as u64);
        match self.dice.below(41) {
            37 | 38 => {
                // The Taproot type is taken off the monitored ones, and put back.
                self.held.clear();
                let removed = self
                    .wallet
                    .clone()
                    .remove_address_type_from_monitor(Taproot)
                    .await;
                self.log
                    .push(format!("{step} the Taproot type is removed -> {removed:?}"));
                if removed.is_ok() {
                    count("type_removed");
                    self.away = true;
                    self.start_events_over().await;
                    self.unloaded(step).await;
                    self.load().await;
                    self.sync(true, "loaded").await;
                }
            }
            39 | 40 => {
                // Another server, with the same mempool or an empty one. What the old one
                // missed is forgotten, as after a restart.
                self.server += 1;
                let url = format!("tcp://127.0.0.1:{}", 60_002 + self.server);
                self.wallet.clone().set_electrum_server(url).await.unwrap();
                self.model.streak.clear();
                count("server_changed");
                self.log.push(format!("{step} another server"));
                if self.dice.one_in(2) {
                    let unconfirmed: Vec<Txid> = self
                        .model
                        .handed
                        .iter()
                        .map(|handed| handed.tx.compute_txid())
                        .filter(|txid| !self.chain.is_confirmed(*txid))
                        .collect();
                    for txid in unconfirmed {
                        self.chain.drop_tx(txid);
                    }
                    self.log
                        .push(format!("{step}   which has an empty mempool"));
                    self.model.update_liveness(&self.chain);
                }
                self.sync(true, "new server").await;
            }
            0..=4 => {
                let order = self.random_order().await;
                let settled = self.visible_settled().await;
                let failing = self.dice.one_in(12);
                if failing {
                    count("failed_commit_ops");
                    self.wallet.store_for_test().fail_commits(true);
                }
                self.chain.plan_broadcasts(&[outcome]);
                let result = Self::send_now(&self.wallet, &order, rate).await;
                self.wallet.store_for_test().fail_commits(false);
                self.log.push(format!(
                    "{step} send {order:?} {outcome:?} failing={failing} -> {result:?}"
                ));
                if failing && matches!(result, Ok(OnchainSendResult::Rejected { .. })) {
                    return Err("a send reported Rejected with its write failing".into());
                }
                self.settle_new("send", before, order.to(), &settled, outcome, &result)?;
                if matches!(order, Order::Child { .. })
                    && matches!(result, Ok(ref sent) if !matches!(sent, OnchainSendResult::Rejected { .. }))
                {
                    count("cpfp_dest_ok");
                }
            }
            // A send whose answer is awaited while other calls run.
            5..=7 => {
                let order = self.random_order().await;
                let settled = self.visible_settled().await;
                let (started, release) = pause_next_broadcast(&self.chain);
                let first = order.clone();
                let sender = self.wallet.clone();
                let mut waiting =
                    tokio::spawn(async move { Self::send_now(&sender, &first, rate).await });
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
                    *self.chain.broadcast_pause.lock().unwrap() = None;
                    self.log
                        .push(format!("{step} send (not sent) {order:?} -> {result:?}"));
                    match result {
                        Err(error) => no_bug("send", &error)?,
                        Ok(_) => return Err("a send ended without a hand-over".into()),
                    }
                    return Ok(());
                }
                let first_tx = self.new_since(before);
                let first_txid = first_tx[0].compute_txid();
                let to = script(order.to());
                if !self.model.by_txid.contains_key(&first_txid) {
                    self.model.update_liveness(&self.chain);
                    let unsettled = self.model.unsettled_payments(&to, &settled, &self.chain);
                    let payments = if unsettled.is_empty() {
                        self.model.payments += 1;
                        vec![self.model.payments]
                    } else {
                        unsettled.clone()
                    };
                    let checked =
                        self.model
                            .check_new_payment(&first_tx[0], &unsettled, &self.chain)?;
                    let strict =
                        self.model
                            .strict_check(&first_tx[0], &to, self.needed(), &self.chain)?;
                    count("new_payment_ok");
                    count_by("strict_pairs_checked_B", strict);
                    if !unsettled.is_empty() {
                        count("forced_ok");
                        count_by("forced_ok_versions_checked_A", checked);
                        if unsettled.len() > 1 {
                            count("joined_several_payments");
                        }
                    }
                    self.model
                        .record(&first_tx, false, &payments, !unsettled.is_empty());
                }
                self.log.push(format!(
                    "{step} send {order:?} awaits its answer: {}",
                    short(&first_txid)
                ));
                let mut stopped = false;
                // Whether another attempt handed the awaited transaction over.
                let mut resent = false;
                for _ in 0..1 + self.dice.below(3) {
                    match self.dice.below(10) {
                        0 | 1 => {
                            self.sync(false, "meanwhile").await;
                        }
                        8 | 9 => {
                            // The app sends the awaited transaction again.
                            let again_plan = plan(&mut self.dice);
                            self.chain.plan_broadcasts(&[again_plan]);
                            let result = self
                                .wallet
                                .clone()
                                .rebroadcast_transaction(first_txid.to_string())
                                .await;
                            self.log.push(format!(
                                "{step}   meanwhile rebroadcast {again_plan:?} -> {result:?}"
                            ));
                            match &result {
                                Ok(OnchainRebroadcastResult::Refused { .. }) => {}
                                Ok(_) => {
                                    count("awaited_rebroadcast_ok");
                                    resent = true;
                                }
                                Err(error) => {
                                    // Nothing was handed over: the plan is not used.
                                    self.chain.broadcast_plan.lock().unwrap().clear();
                                    no_bug("rebroadcast meanwhile", error)?;
                                }
                            }
                        }
                        2 => {
                            // A bump of the one that is awaited, or of another row.
                            let rows = self.rows().await;
                            if rows.is_empty() {
                                continue;
                            }
                            let row = rows[self.dice.below(rows.len())].clone();
                            let original: Txid = row.txid.parse().unwrap();
                            let bump_before = self.chain.broadcast_count();
                            let bump_plan = plan(&mut self.dice);
                            self.chain.plan_broadcasts(&[bump_plan]);
                            let bump_rate = super::send::rate(8 + self.dice.below(40) as u64);
                            let result = at_the_rate_named(bump_rate, |rate| {
                                self.wallet.clone().bump_fee_by_rbf(row.txid.clone(), rate)
                            })
                            .await;
                            self.log.push(format!(
                                "{step}   meanwhile bump {} {bump_plan:?} -> {result:?}",
                                &row.txid[..8]
                            ));
                            self.settle_bump(bump_before, original, bump_plan, &result)?;
                        }
                        3 if !stopped && self.dice.one_in(2) => {
                            // The app is closed while the answer is on its way.
                            self.held.clear();
                            self.wallet.clone().stop().await.unwrap();
                            stopped = true;
                            count("restart_during_broadcast");
                            self.log.push(format!("{step}   meanwhile stop"));
                            break;
                        }
                        _ => {
                            let second = self.random_order().await;
                            let second_settled = self.visible_settled().await;
                            let second_before = self.chain.broadcast_count();
                            let second_plan = plan(&mut self.dice);
                            self.chain.plan_broadcasts(&[second_plan]);
                            let result = Self::send_now(&self.wallet, &second, rate).await;
                            self.log.push(format!(
                                "{step}   meanwhile send {second:?} {second_plan:?} -> {result:?}"
                            ));
                            self.settle_new(
                                "send meanwhile",
                                second_before,
                                second.to(),
                                &second_settled,
                                second_plan,
                                &result,
                            )?;
                        }
                    }
                }
                let failing = !stopped && self.dice.one_in(6);
                if failing {
                    count("failed_commit_ops");
                    self.wallet.store_for_test().fail_commits(true);
                }
                self.chain.plan_broadcasts(&[outcome]);
                release.send(()).unwrap();
                let result = waiting.await.unwrap();
                if !stopped {
                    self.wallet.store_for_test().fail_commits(false);
                }
                self.log.push(format!(
                    "{step} send (awaited) {outcome:?} failing={failing} stopped={stopped} -> \
                     {result:?}"
                ));
                match &result {
                    Ok(OnchainSendResult::Rejected { .. }) => {
                        if failing || stopped {
                            return Err(
                                "an awaited send reported Rejected though that was not stored"
                                    .into(),
                            );
                        }
                        if matches!(
                            outcome,
                            FakeBroadcast::Lose | FakeBroadcast::AcceptAndLoseReply
                        ) {
                            return Err(format!(
                                "awaited send: reported Rejected, the server was to {outcome:?}"
                            ));
                        }
                        if resent {
                            return Err("awaited send: reported Rejected, which frees its coins, \
                                 after another attempt handed the transaction over"
                                .into());
                        }
                        let at = self.model.by_txid[&first_txid];
                        self.model.handed[at].in_network = false;
                    }
                    Ok(_) => {}
                    Err(error) => return Err(format!("awaited send failed: {error:?}")),
                }
                if stopped {
                    self.reopen(step, false).await;
                }
            }
            8 | 9 => {
                // Prepare a payment, a child or a bump.
                if self.dice.one_in(4) {
                    let Some(row) = any_row else { return Ok(()) };
                    let bump_rate = super::send::rate(8 + self.dice.below(40) as u64);
                    let prepared = at_the_rate_named(bump_rate, |rate| {
                        self.wallet
                            .clone()
                            .prepare_bump_fee_by_rbf(row.txid.clone(), rate)
                    })
                    .await;
                    match prepared {
                        Ok(prepared) => self
                            .held
                            .push((prepared, HeldKind::Bump(row.txid.parse().unwrap()))),
                        Err(error) => no_bug("prepare bump", &error)?,
                    }
                    return Ok(());
                }
                let order = self.random_order().await;
                match Self::prepare(&self.wallet, &order, rate).await {
                    Ok(prepared) => self.held.push((prepared, HeldKind::New(order))),
                    Err(error) => no_bug("prepare", &error)?,
                }
            }
            10..=12 => {
                if self.held.is_empty() {
                    return Ok(());
                }
                let at = self.dice.below(self.held.len());
                let (prepared, kind) = self.held.remove(at);
                if self.dice.one_in(5) {
                    let _ = prepared.cancel().await;
                    return Ok(());
                }
                let settled = self.visible_settled().await;
                self.chain.plan_broadcasts(&[outcome]);
                let result = prepared.clone().broadcast().await;
                match kind {
                    HeldKind::New(order) => {
                        self.log.push(format!(
                            "{step} prepared {order:?} {outcome:?} -> {result:?}"
                        ));
                        self.settle_new(
                            "prepared",
                            before,
                            order.to(),
                            &settled,
                            outcome,
                            &result,
                        )?;
                    }
                    HeldKind::Bump(original) => {
                        self.log.push(format!(
                            "{step} prepared bump of {} {outcome:?} -> {result:?}",
                            short(&original)
                        ));
                        self.settle_bump(before, original, outcome, &result)?;
                    }
                }
            }
            13..=15 => {
                // A bump of a listed row, or of any transaction ever handed over.
                let target = if self.dice.one_in(5) {
                    any_handed.map(|at| self.model.handed[at].tx.compute_txid())
                } else {
                    any_row.map(|row| row.txid.parse().unwrap())
                };
                let Some(original) = target else {
                    return Ok(());
                };
                self.chain.plan_broadcasts(&[outcome]);
                let bump_rate = super::send::rate(8 + self.dice.below(40) as u64);
                let result = at_the_rate_named(bump_rate, |rate| {
                    self.wallet
                        .clone()
                        .bump_fee_by_rbf(original.to_string(), rate)
                })
                .await;
                self.log.push(format!(
                    "{step} bump {} {outcome:?} -> {result:?}",
                    short(&original)
                ));
                self.settle_bump(before, original, outcome, &result)?;
            }
            16 | 17 => {
                let target = if self.dice.one_in(5) {
                    any_handed.map(|at| self.model.handed[at].tx.compute_txid().to_string())
                } else {
                    any_row.map(|row| row.txid)
                };
                let Some(txid) = target else { return Ok(()) };
                self.chain.plan_broadcasts(&[outcome]);
                let result = self
                    .wallet
                    .clone()
                    .rebroadcast_transaction(txid.clone())
                    .await;
                self.log.push(format!(
                    "{step} rebroadcast {} {outcome:?} -> {result:?}",
                    &txid[..8]
                ));
                let new = self.new_since(before);
                match &result {
                    Ok(answer) => {
                        let refused = matches!(answer, OnchainRebroadcastResult::Refused { .. });
                        if new
                            .iter()
                            .any(|tx| !self.model.by_txid.contains_key(&tx.compute_txid()))
                        {
                            return Err("a rebroadcast handed over a new transaction".into());
                        }
                        if !refused {
                            count("rebroadcast_ok");
                        }
                        self.model.record(&new, refused, &[], false);
                    }
                    Err(error) => {
                        self.chain.broadcast_plan.lock().unwrap().clear();
                        no_bug("rebroadcast", error)?;
                        if !new.is_empty() {
                            return Err("rebroadcast: handed over and failed".into());
                        }
                    }
                }
            }
            18 | 19 => {
                // Dismiss a listed row, or any transaction ever handed over.
                let unlisted = self.dice.one_in(4);
                let target = if unlisted {
                    any_handed.map(|at| self.model.handed[at].tx.compute_txid().to_string())
                } else {
                    any_row.map(|row| row.txid)
                };
                let Some(txid) = target else { return Ok(()) };
                let listed: HashSet<String> = rows.iter().map(|row| row.txid.clone()).collect();
                let confirmed = self.known_confirmed();
                let result = self
                    .wallet
                    .clone()
                    .dismiss_dropped_broadcast(txid.clone())
                    .await;
                self.log
                    .push(format!("{step} dismiss {} -> {result:?}", &txid[..8]));
                match result {
                    Ok(()) => {
                        count("dismiss_ok");
                        if !listed.contains(&txid) {
                            count("dismiss_unlisted_ok");
                        }
                        self.model
                            .dismiss(txid.parse().unwrap(), &listed, &confirmed);
                    }
                    Err(error) => no_bug("dismiss", &error)?,
                }
            }
            20 => {
                // A child that pays the wallet itself.
                let unconfirmed = self.unconfirmed().await;
                if unconfirmed.is_empty() {
                    return Ok(());
                }
                let parent = unconfirmed[self.dice.below(unconfirmed.len())].clone();
                self.chain.plan_broadcasts(&[outcome]);
                let result = at_the_rate_named(rate, |rate| {
                    self.wallet
                        .clone()
                        .accelerate_by_cpfp(parent.clone(), Some(rate), None)
                })
                .await;
                self.log.push(format!(
                    "{step} child of {} {outcome:?} -> {result:?}",
                    &parent[..8]
                ));
                let new = self.new_since(before);
                match &result {
                    Ok(outcome) => {
                        let refused = matches!(outcome, OnchainSendResult::Rejected { .. });
                        self.model.payments += 1;
                        let payments = vec![self.model.payments];
                        if !refused {
                            count("cpfp_own_ok");
                        }
                        self.model.record(&new, refused, &payments, false);
                    }
                    Err(error) => {
                        self.chain.broadcast_plan.lock().unwrap().clear();
                        no_bug("child", error)?;
                    }
                }
            }
            21..=24 => {
                let failing = self.dice.one_in(10);
                if failing {
                    count("failed_commit_ops");
                    self.wallet.store_for_test().fail_commits(true);
                }
                let ok = self.sync(!failing, &format!("{step}")).await;
                self.wallet.store_for_test().fail_commits(false);
                let _ = ok;
            }
            25 | 26 => {
                let Some(at) = any_handed else { return Ok(()) };
                let txid = self.model.handed[at].tx.compute_txid();
                if !self.chain.is_confirmed(txid) {
                    self.chain.drop_tx(txid);
                    self.log
                        .push(format!("{step} server forgets {}", short(&txid)));
                }
            }
            27 => {
                let Some(at) = any_handed else { return Ok(()) };
                if self.model.handed[at].in_network {
                    let back = self.chain.relay(&self.model.handed[at].tx);
                    let txid = self.model.handed[at].tx.compute_txid();
                    self.log
                        .push(format!("{step} server gets {} back: {back}", short(&txid)));
                }
            }
            28 | 29 => {
                if self.dice.one_in(3) {
                    // Blocks without any of the wallet's transactions.
                    for _ in 0..1 + self.dice.below(3) {
                        self.chain.mine();
                    }
                    self.log
                        .push(format!("{step} empty blocks, tip {}", self.chain.tip()));
                    return Ok(());
                }
                let Some(at) = any_handed else { return Ok(()) };
                if self.model.handed[at].in_network && self.blocks < 14 {
                    let known: Vec<Transaction> = self
                        .model
                        .handed
                        .iter()
                        .filter(|handed| handed.in_network)
                        .map(|handed| handed.tx.clone())
                        .collect();
                    let tx = self.model.handed[at].tx.clone();
                    let was = self.chain.is_confirmed(tx.compute_txid());
                    let mined = self.chain.mine_tx(&tx, &known);
                    self.blocks += usize::from(mined);
                    if mined && !was {
                        count("mined");
                        let payments = &self.model.handed[at].payments;
                        let newer = self.model.handed[at + 1..]
                            .iter()
                            .any(|other| other.payments.iter().any(|p| payments.contains(p)));
                        if newer {
                            count("mined_older_version");
                        }
                    }
                    self.log.push(format!(
                        "{step} miner confirms {}: {mined}",
                        short(&tx.compute_txid())
                    ));
                }
            }
            30 => {
                let unsettled_before = self
                    .model
                    .handed
                    .iter()
                    .any(|handed| self.model.stands(handed, &self.chain) && handed.follow_up);
                self.held.clear();
                self.wallet.clone().stop().await.unwrap();
                let apart = self.dice.one_in(3);
                self.log.push(format!("{step} restart (apart: {apart})"));
                self.reopen(step, apart).await;
                count("restart");
                if unsettled_before {
                    count("restart_with_unsettled_payment");
                }
            }
            31 => {
                // The last blocks are replaced; never one six deep, never a funding block.
                let depth = 1 + self.dice.below(3) as u32;
                let tip = self.chain.tip();
                if tip >= self.funded_tip + depth && self.dice.one_in(2) {
                    self.chain.reorg_from(tip + 1 - depth);
                    count("reorg");
                    self.log
                        .push(format!("{step} reorg of the last {depth} blocks"));
                }
            }
            33..=35 => {
                // An outage: the server's mempool is empty, and the wallet syncs past it.
                let unconfirmed: Vec<Txid> = self
                    .model
                    .handed
                    .iter()
                    .map(|handed| handed.tx.compute_txid())
                    .filter(|txid| !self.chain.is_confirmed(*txid))
                    .collect();
                for txid in unconfirmed {
                    self.chain.drop_tx(txid);
                }
                self.log.push(format!("{step} server forgets everything"));
                self.model.update_liveness(&self.chain);
                for _ in 0..self.misses + self.dice.below(2) as u32 {
                    self.sync(true, "outage").await;
                }
            }
            32 => {
                if self.dice.one_in(2) {
                    self.insist(rate).await?;
                } else if self.options.audit {
                    self.audit(false).await?;
                }
            }
            _ => {
                let fee = self
                    .wallet
                    .clone()
                    .calculate_total_fee(address_of(0x30), 10_000, rate, None)
                    .await;
                if let Err(error) = fee {
                    no_bug("quote", &error)?;
                }
            }
        }
        Ok(())
    }

    fn final_checks(&self) -> Result<(), String> {
        let dead = self
            .model
            .handed
            .iter()
            .filter(|handed| self.model.dead(&handed.tx, &self.chain))
            .count();
        count_by("six_deep_dead_versions", dead as u64);
        for payment in 1..=self.model.payments {
            let confirmed: Vec<&Handed> = self
                .model
                .handed
                .iter()
                .filter(|handed| handed.payments.contains(&payment))
                .filter(|handed| !handed.dismissed)
                .filter(|handed| self.chain.is_confirmed(handed.tx.compute_txid()))
                .collect();
            for (at, one) in confirmed.iter().enumerate() {
                for other in confirmed.iter().skip(at + 1) {
                    if !free(one, other) {
                        return Err(format!(
                            "payment {payment} was confirmed twice: {} and {}",
                            short(&one.tx.compute_txid()),
                            short(&other.tx.compute_txid())
                        ));
                    }
                }
            }
        }
        for (at, one) in self.model.handed.iter().enumerate() {
            for other in &self.model.handed[at + 1..] {
                let same = one
                    .payments
                    .iter()
                    .any(|payment| other.payments.contains(payment));
                let both =
                    self.model.stands(one, &self.chain) && self.model.stands(other, &self.chain);
                if same && both && !free(one, other) && !shares_input(&one.tx, &other.tx) {
                    return Err(format!(
                        "{} and {} are one payment and can both confirm",
                        short(&one.tx.compute_txid()),
                        short(&other.tx.compute_txid())
                    ));
                }
            }
        }
        Ok(())
    }
}

async fn history(seed: u64, options: Options, log: &mut Vec<String>) -> Result<(), String> {
    let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let sizes = [12_000u64, 20_000, 35_000, 60_000];
    let coins: Vec<u64> = (0..8).map(|_| sizes[dice.below(sizes.len())]).collect();
    let wallet = funded(dir.path(), &chain, &coins).await;
    // A second address type with coins of its own, which the history unloads and loads.
    wallet
        .clone()
        .add_address_type_to_monitor(Taproot)
        .await
        .unwrap();
    for _ in 0..2 {
        fund_type(&wallet, &chain, Taproot, sizes[dice.below(sizes.len())]).await;
    }
    wallet.clone().sync().await.unwrap();
    let misses = 1 + dice.below(2) as u32;
    let funded_tip = chain.tip();
    let mut run = Run {
        seed,
        broken: None,
        server: 0,
        dice,
        rough: Dice(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1),
        dir,
        chain,
        wallet,
        model: Model::default(),
        held: Vec::new(),
        log: Vec::new(),
        misses,
        options,
        blocks: 0,
        funded_tip,
        told: HashMap::new(),
        away: false,
    };
    run.tune();
    count("histories");
    if options.away && seed % 3 == 1 {
        // The app turned the type off before the history starts. It is back at the
        // first restart.
        run.wallet
            .clone()
            .remove_address_type_from_monitor(Taproot)
            .await
            .unwrap();
        count("started_away");
        run.away = true;
    }
    run.start_events_over().await;
    let mut outcome = Ok(());
    for step in 0..options.steps {
        count("steps");
        outcome = run.step(step).await;
        if outcome.is_ok() {
            outcome = run.check_events().await;
        }
        if let (Ok(()), Some(broken)) = (&outcome, run.broken.take()) {
            outcome = Err(broken);
        }
        run.see_list().await;
        run.model.update_liveness(&run.chain);
        if outcome.is_err() {
            break;
        }
    }
    if outcome.is_ok() {
        outcome = run.final_checks();
    }
    if outcome.is_ok() && options.audit {
        outcome = run.audit(false).await;
    }
    if outcome.is_err() {
        // What the store holds, for whoever reads the failure.
        let rows = run.wallet.store_for_test().query_for_test(
            "SELECT COALESCE(group_concat(substr(txid,1,8) || ':' || state || ':' || kind || \
             ':' || attempts || ':[' || replace(payments, ',', ' ') || ']', ' | '), '') \
             FROM (SELECT * FROM broadcasts ORDER BY created_at, rowid)",
        );
        run.log.push(format!("rows: {rows}"));
        let settled = run.visible_settled().await;
        let model: Vec<String> = run
            .model
            .handed
            .iter()
            .map(|handed| {
                let txid = handed.tx.compute_txid();
                format!(
                    "{}:{:?}{}{}{}",
                    short(&txid),
                    handed.payments,
                    if settled.contains(&txid.to_string()) {
                        ":settled"
                    } else {
                        ""
                    },
                    if run.model.stands(handed, &run.chain) {
                        ":stands"
                    } else {
                        ""
                    },
                    if handed.dismissed { ":dismissed" } else { "" },
                )
            })
            .collect();
        run.log.push(format!("model: {}", model.join(" | ")));
    }
    log.append(&mut run.log);
    outcome
}

async fn histories(first_seed: u64, count: u64, options: Options) {
    for seed in first_seed..first_seed + count {
        let mut log = Vec::new();
        let outcome = history(seed, options, &mut log).await;
        if let Err(broken) = outcome {
            panic!(
                "seed {seed} (margin {}): {broken}\n{}",
                options.strict_margin,
                log.join("\n")
            );
        }
        // `PAYMENTS_TRACE=1` shows a history that held, to compare two runs of a seed.
        assert!(
            std::env::var("PAYMENTS_TRACE").is_err(),
            "seed {seed} held:\n{}",
            log.join("\n")
        );
    }
}

/// The README's promise: after as many syncs as the wallet needs to drop a transaction,
/// a payment no server lists is not settled. No margin on top.
const PROMISED: Options = Options {
    strict_margin: 0,
    steps: 70,
    audit: true,
    away: true,
    rough: true,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_history_pays_a_payment_twice_1() {
    histories(1, 40, PROMISED).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_history_pays_a_payment_twice_2() {
    histories(1_001, 40, PROMISED).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_history_pays_a_payment_twice_3() {
    histories(2_001, 40, PROMISED).await;
    // The histories reach what they are for. Counted over the process, so over this part
    // at least.
    for (name, least) in [
        ("new_payment_ok", 150),
        ("forced_ok", 10),
        ("strict_pairs_checked_B", 10),
        ("refused_dropped", 5),
        ("refused_unsettled", 5),
        ("bump_ok", 20),
        ("rebroadcast_ok", 5),
        ("dismiss_ok", 5),
        ("cpfp_own_ok", 1),
        ("restart", 10),
        ("mined", 10),
        ("failed_commit_ops", 10),
        ("insist_runs", 5),
        ("audits", 40),
        ("opened_without_a_type", 5),
        ("away_audits", 20),
        ("started_away", 10),
        ("type_removed", 20),
        ("server_changed", 20),
        ("awaited_rebroadcast_ok", 5),
        ("settled_addresses_quoted", 20),
        ("partly_answered_syncs", 20),
        ("synced_again_at_once", 20),
        ("events_told", 200),
        ("events_replaced", 10),
        ("events_evicted", 30),
        ("event_checks", 1_000),
        ("events_kept_over_a_restart", 10),
    ] {
        assert!(reached_of(name) >= least, "{name}: {}", reached());
    }
}

/// Histories that found something once. A seed repeats its history, so each is kept:
///
/// - 2038: an original came back in an account that still counted its dropped fee bump;
/// - 300504: a refused send that stood behind a fee bump came back when the transaction
///   in front of the bump was dropped;
/// - 310124: a refused send that stood behind a confirmed transaction came back when
///   the block was reorganised away;
/// - 300056, 310259: an account kept a dropped transaction that another account had
///   taken out, and with it the transaction it spends from;
/// - 320035: an account kept a transaction that had lost to a block only another
///   account knew of, and with it the dropped transactions it spends from;
/// - 300265, 301057, 300826, 311067: other shapes of these;
/// - 720044: a payment of a type that was turned off, in a block, was listed as dropped;
/// - 604033: a lost payment stayed accepted while a later child of it waited for its own
///   second miss;
/// - 960437: a payment the server had lost stayed accepted after a rebroadcast whose answer
///   was lost;
/// - 960225, 960774: no fault of the wallet. A dismissed payment that a server listed again
///   was bumped, and the check asked the bump to share a coin with the payment made after
///   the dismissal;
/// - 906030: no fault of the wallet. A payment only a turned-off account counted came
///   into the list, and the check took it for a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_histories_that_found_something_hold() {
    let as_found = Options {
        away: false,
        rough: false,
        ..PROMISED
    };
    for seed in [
        2_038, 300_504, 310_124, 300_056, 310_259, 320_035, 300_265, 301_057, 300_826, 311_067,
    ] {
        histories(seed, 1, as_found).await;
    }
    let as_found = Options {
        rough: false,
        ..PROMISED
    };
    histories(720_044, 1, as_found).await;
    for seed in [604_033, 960_437, 960_225, 960_774, 906_030] {
        histories(seed, 1, PROMISED).await;
    }
}

/// More histories, for a run after a change to how payments are guarded:
/// `PAYMENTS_SEEDS=100000..100200 PAYMENTS_MARGIN=0`, with `--ignored`. `PAYMENTS_SHOW=1`
/// fails the run with what the histories reached.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "long: run after a change to how payments are guarded"]
async fn no_history_pays_a_payment_twice_long() {
    let range = std::env::var("PAYMENTS_SEEDS").unwrap_or_else(|_| "100000..100100".into());
    let (from, to) = range.split_once("..").unwrap();
    let (from, to): (u64, u64) = (from.parse().unwrap(), to.parse().unwrap());
    let margin = std::env::var("PAYMENTS_MARGIN")
        .ok()
        .and_then(|margin| margin.parse().ok())
        .unwrap_or(0);
    histories(
        from,
        to - from,
        Options {
            strict_margin: margin,
            ..PROMISED
        },
    )
    .await;
    assert!(std::env::var("PAYMENTS_SHOW").is_err(), "{}", reached());
}
