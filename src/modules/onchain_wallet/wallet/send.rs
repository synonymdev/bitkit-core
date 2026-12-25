//! Sending, fee bumps and fee estimates.
//!
//! A send has two halves. Building picks coins, builds and signs the transaction, checks the
//! signed transaction against what was asked for, and holds its coins, all under the state
//! lock and without the network. Broadcasting stores the transaction before the server sees
//! it, hands it over with no lock held, and records what the server said:
//!
//! - accepted: the transaction stays, marked as taken by a server;
//! - rejected: it is taken out again and its coins are free, and that is stored;
//! - unknown: it stays with its coins spent until a sync settles it.
//!
//! The store never forgets a transaction that may be in the network: the row and the
//! wallets' change sets that record it commit in one SQLite transaction before the
//! broadcast, so a crash at any later point finds it again on the next open.
//!
//! [`OnchainWallet::commit`] is the wallet's only write: every account's staged changes,
//! the side writes queued for them, the broadcast rows and the events that tell the change
//! go out in one store transaction, so no part of a change reaches the disk without the
//! rest.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use bdk_chain::ChainPosition;
use bdk_wallet::{KeychainKind, LocalOutput};
use bitcoin::psbt::Psbt;
use bitcoin::{Address, Amount, FeeRate, OutPoint, ScriptBuf, Transaction, TxOut, Txid};

use super::super::electrum::{needs_reconnect, BroadcastReply, Broadcaster};
use super::super::errors::OnchainWalletError;
use super::super::store::{AccountWrite, BroadcastRow, BroadcastWrite, RetiredRow};
use super::super::types::{
    OnchainBroadcastKind, OnchainBroadcastState, OnchainCoinSelectionAlgorithm, OnchainFeeEstimate,
    OnchainFeeRate, OnchainOutPoint, OnchainPendingBroadcast, OnchainRebroadcastResult,
    OnchainSendAllQuote, OnchainSendResult, OnchainWalletAccount, OnchainWalletUtxo,
};
use super::build::{self, Coin, Plan, Remainder, Short};
use super::coins::{CoinClass, Counted};
use super::rivals::{rate_of, Beside, Rivals};
use super::select::{self, Candidate};
use super::{
    events, now_secs, output_total, transaction_fee, AccountWallet, Aggregate, OnchainWallet,
    WalletState, MAX_DERIVATION_INDEX, MAX_WALLET_OUTPUT_SATS,
};
use crate::ffi_guard::{catch_panic, lock_or_recover};

mod broadcasting;
mod building;
mod calls;
mod settling;

pub(super) use settling::Misses;

/// 1 sat/vB, the lowest rate nodes relay by default.
pub(in super::super) const MIN_FEE_RATE_SAT_PER_KWU: u64 = 250;
/// 5,000 sat/vB. No block has needed a rate near it; a higher one is a rate typed in the
/// wrong unit, and would burn the payment's worth in fees.
pub(in super::super) const MAX_FEE_RATE_SAT_PER_KWU: u64 = 1_250_000;
/// Nodes do not relay a heavier transaction.
const MAX_STANDARD_TX_WEIGHT: u64 = 400_000;
/// How long a prepared send holds its coins.
pub(super) const DEFAULT_PREPARED_TTL_SECS: u64 = 600;
/// How long after a broadcast a server's "not in my history" is not believed: its index may
/// be behind its mempool.
pub(super) const DEFAULT_EVICTION_GRACE_SECS: u64 = 30;
/// How many syncs must find the server without a tracked transaction before it
/// is dropped. They need not follow each other, and the second counts only after
/// [`MISS_GAP_SECS`].
pub(super) const DEFAULT_MISSES_BEFORE_DROP: u32 = 2;
/// How far apart two syncs that miss a transaction have to be for the second to drop it.
/// A server that was restarted has its mempool back by then.
const MISS_GAP_SECS: u64 = 60;
/// How long a broadcast with no known outcome must be untouched before it can be
/// dismissed: two weeks, after which nodes drop an unconfirmed transaction by default.
pub(super) const DEFAULT_UNKNOWN_DISMISS_AGE_SECS: u64 = 14 * 24 * 60 * 60;
/// How many confirmations a broadcast's row is kept for, so that a reorg that takes the
/// transaction out of its block finds it tracked.
const CONFIRMATIONS_KEPT: u32 = 6;
/// How many tracked transactions one sync asks the server about. The others wait for the
/// next sync, which starts where this one ended.
pub(in super::super) const MAX_LOOKUPS_PER_SYNC: usize = 20;
/// How far back a chain of transactions the wallets do not count is followed.
const MAX_UNCOUNTED_ANCESTORS: usize = 64;
/// How many unconfirmed ancestors of a parent a CPFP rate looks at. Nodes relay at most 25.
const MAX_PACKAGE_ANCESTORS: usize = 25;
/// How often a replacement's minimum rate is worked out again before it is named.
const MAX_RATE_ROUNDS: usize = 16;
const MAX_FEE_TARGETS: usize = 32;
/// The longest confirmation target bitcoind estimates for.
const MAX_FEE_TARGET_BLOCKS: u32 = 1008;
/// The confirmation targets behind `calculate_cpfp_fee_rate`.
const CPFP_URGENT_TARGET_BLOCKS: u16 = 2;
const CPFP_NORMAL_TARGET_BLOCKS: u16 = 6;

/// A transaction that was built and signed and holds its coins until it is broadcast,
/// cancelled or expired. It is in memory only: nothing of it was sent, so a restart may
/// forget it.
struct Prepared {
    tx: Arc<Transaction>,
    txid: Txid,
    kind: OnchainBroadcastKind,
    replaces: Option<Txid>,
    fee_sats: u64,
    /// The change address the transaction takes, kept from other sends while it is held.
    change: Option<(OnchainWalletAccount, u32)>,
    created_at: u64,
    /// Set while a broadcast of it runs, so it neither expires nor is cancelled under it.
    dispatching: bool,
}

/// What the wallet tracks for sends, beside the BDK wallets.
pub(super) struct SendBook {
    next_id: u64,
    prepared: HashMap<u64, Prepared>,
    /// Coins held by a built transaction that the wallets do not know yet, by its id. A fee
    /// bump holds only the coins it adds: the others are spent by the transaction it
    /// replaces, and holding them would let one prepared bump block the next.
    reserved: HashMap<OutPoint, u64>,
    /// The stored broadcasts, as they are in the store or will be after the next write.
    broadcasts: HashMap<Txid, BroadcastRow>,
    /// Broadcasts the wallet stopped tracking whose transactions can still confirm: one a
    /// fee bump replaced, one the app dismissed. The change address of each stays taken,
    /// and one that was not dismissed still counts as a version of its payment.
    retired: HashMap<Txid, RetiredRow>,
    /// Row changes a failed write left behind. They go out with the next write, in order.
    unwritten: Vec<BroadcastWrite>,
    /// How many broadcasts are handing each transaction to a server right now. A count,
    /// because a rebroadcast can start while the first broadcast still waits.
    in_flight: HashMap<Txid, u32>,
}

/// [`SendBook::mark`].
struct Mark {
    broadcasts: HashMap<Txid, BroadcastRow>,
    retired: HashMap<Txid, RetiredRow>,
    unwritten: usize,
}

/// [`SendBook::unsettled_payments_to`].
#[derive(Default)]
struct Unsettled<'a> {
    /// The payments, by the txid of the first transaction of each.
    payments: Vec<Txid>,
    /// Their transactions, in the order a coin is taken for each.
    versions: Vec<(&'a BroadcastRow, bool)>,
}

/// A transaction that is stored and about to be handed to a server.
struct Recorded {
    tx: Arc<Transaction>,
    last_seen: u64,
    fee_sats: u64,
}

impl SendBook {
    pub(super) fn new(rows: Vec<BroadcastRow>, retired: Vec<RetiredRow>) -> Self {
        Self {
            next_id: 1,
            prepared: HashMap::new(),
            reserved: HashMap::new(),
            broadcasts: rows.into_iter().map(|row| (row.txid, row)).collect(),
            retired: retired
                .into_iter()
                .map(|retired| (retired.row.txid, retired))
                .collect(),
            unwritten: Vec::new(),
            in_flight: HashMap::new(),
        }
    }

    fn release(&mut self, id: u64) {
        self.reserved.retain(|_, holder| *holder != id);
    }

    /// Whether no transaction is stored.
    pub(super) fn is_empty(&self) -> bool {
        self.broadcasts.is_empty() && self.retired.is_empty()
    }

    /// Whether a stored transaction, tracked or retired, or one that is built and not
    /// broadcast yet, spends a coin of `wallet` or pays it. Only that account says where
    /// such a transaction stands. One the app dismissed does not count: the app gave it
    /// up, and nothing is left to settle.
    pub(super) fn needs(&self, wallet: &AccountWallet) -> bool {
        self.versions()
            .map(|(row, _)| &row.tx)
            .chain(self.prepared.values().map(|prepared| &prepared.tx))
            .any(|tx| {
                let (sent, received) = wallet.sent_and_received(tx);
                sent + received > Amount::ZERO
            })
    }

    fn begin_attempt(&mut self, txid: Txid) {
        let running = self.in_flight.entry(txid).or_insert(0);
        *running = running.saturating_add(1);
    }

    fn end_attempt(&mut self, txid: Txid) {
        if let Some(running) = self.in_flight.get_mut(&txid) {
            *running = running.saturating_sub(1);
            if *running == 0 {
                self.in_flight.remove(&txid);
            }
        }
    }

    fn attempt_running(&self, txid: &Txid) -> bool {
        self.in_flight.contains_key(txid)
    }

    /// Whether this store handed `txid` to a server.
    pub(super) fn made(&self, txid: &Txid) -> bool {
        self.broadcasts.contains_key(txid) || self.retired.contains_key(txid)
    }

    /// The transaction the tracked `txid` was made to replace.
    pub(super) fn replaces(&self, txid: &Txid) -> Option<Txid> {
        self.broadcasts.get(txid).and_then(|row| row.replaces)
    }

    /// Whether the app dismissed `txid`.
    pub(super) fn dismissed(&self, txid: &Txid) -> bool {
        self.retired
            .get(txid)
            .is_some_and(|retired| retired.dismissed)
    }

    /// The transactions whose only broadcast has no answer the rows know of, each with
    /// the transaction it replaces. With `running`, only the ones being handed over now.
    pub(super) fn unanswered(&self, running: bool) -> Vec<(Txid, Option<Txid>)> {
        self.broadcasts
            .values()
            .filter(|row| row.state == OnchainBroadcastState::Unknown && row.attempts <= 1)
            .filter(|row| !row.confirmed && (!running || self.attempt_running(&row.txid)))
            .map(|row| (row.txid, row.replaces))
            .collect()
    }

    /// The tracked transaction `txid`, unless its row says the wallets dropped it.
    pub(super) fn standing(&self, txid: &Txid) -> Option<Arc<Transaction>> {
        self.broadcasts
            .get(txid)
            .filter(|row| row.state != OnchainBroadcastState::Dropped && !row.conflicted)
            .map(|row| Arc::clone(&row.tx))
    }

    /// Where the rows stand, to put them back when a write fails.
    fn mark(&self) -> Mark {
        Mark {
            broadcasts: self.broadcasts.clone(),
            retired: self.retired.clone(),
            unwritten: self.unwritten.len(),
        }
    }

    /// Puts the rows back as they were at `mark`: a write that failed stored none of what
    /// came after it.
    fn rewind(&mut self, mark: Mark) {
        self.broadcasts = mark.broadcasts;
        self.retired = mark.retired;
        self.unwritten.truncate(mark.unwritten);
    }

    /// The stored transactions, tracked or retired, that the wallets count now.
    pub(super) fn counted(&self, aggregate: &Aggregate) -> HashSet<Txid> {
        let view = Counted::new(aggregate);
        self.broadcasts
            .keys()
            .chain(self.retired.keys())
            .filter(|txid| view.counts(txid))
            .copied()
            .collect()
    }

    /// The stored row of `txid`, tracked or retired.
    fn version(&self, txid: &Txid) -> Option<&BroadcastRow> {
        self.broadcasts
            .get(txid)
            .or_else(|| self.retired.get(txid).map(|retired| &retired.row))
    }

    /// Every stored transaction that may still confirm and that the app did not dismiss,
    /// with whether it is tracked.
    fn versions(&self) -> impl Iterator<Item = (&BroadcastRow, bool)> {
        let tracked = self.broadcasts.values().map(|row| (row, true));
        let retired = self
            .retired
            .values()
            .filter(|retired| !retired.dismissed)
            .map(|retired| (&retired.row, false));
        tracked.chain(retired)
    }

    /// The payments to one of `scripts` whose outcome is not settled, with every stored
    /// transaction of them.
    ///
    /// A payment is settled while a server lists one of its transactions or one is in a
    /// block: its row is `Accepted`. Until then any of its transactions that was handed to
    /// a server may confirm: one whose answer is still awaited, one a server dropped, one a
    /// fee bump replaced. A new payment to the same script must share an input with each
    /// of them, so that only one of them all can confirm.
    ///
    /// This reads the rows only, never which transactions the wallets count: a wallet
    /// counts a transaction before a server answered for it, and counts a replaced one
    /// again when its replacement is dropped.
    fn unsettled_payments_to(&self, scripts: &[ScriptBuf]) -> Unsettled<'_> {
        let mut found = Unsettled::default();
        if scripts.is_empty() {
            return found;
        }
        let pays = |row: &BroadcastRow| {
            row.tx
                .output
                .iter()
                .any(|output| scripts.contains(&output.script_pubkey))
        };
        let settled: HashSet<Txid> = self
            .broadcasts
            .values()
            .filter(|row| row.state == OnchainBroadcastState::Accepted)
            .flat_map(|row| row.payments.iter().copied())
            .collect();
        let mut payments: Vec<Txid> = self
            .versions()
            .filter(|(row, _)| pays(row))
            .flat_map(|(row, _)| row.payments.iter().copied())
            .filter(|payment| !settled.contains(payment))
            .collect();
        payments.sort();
        payments.dedup();
        if payments.is_empty() {
            return found;
        }
        let mut versions: Vec<(&BroadcastRow, bool)> = self
            .versions()
            .filter(|(row, _)| {
                row.payments
                    .iter()
                    .any(|payment| payments.contains(payment))
            })
            .collect();
        // One whose answer is awaited first: its coins cannot be shared, and the error
        // that says so is the one the app can act on. Then the oldest, which has the
        // fewest coins, so one coin serves its fee bumps too.
        versions.sort_by_key(|(row, tracked)| {
            let awaited = *tracked && row.state == OnchainBroadcastState::Unknown;
            (!awaited, row.created_at, row.txid)
        });
        found.payments = payments;
        found.versions = versions;
        found
    }

    /// The stored transactions `row` took the place of: the earlier ones of its payments
    /// that spend one of its coins. With `row` in the network, none of them can confirm
    /// beside it. Tracked ones first (`true`), then retired ones.
    ///
    /// Within a payment a later transaction has a later `created_at`
    /// ([`Self::created_at_for`]).
    fn replaced_in_payment(&self, row: &BroadcastRow) -> Vec<(Txid, bool)> {
        self.beside_in_payment(row, false)
    }

    /// The tracked transactions that cannot confirm beside `row`, which a server lists:
    /// the ones of its payments that spend one of its coins, made before it or after it.
    /// A follow-up send or a fee bump that was lost on its way is one made after: it
    /// cannot be sent again over `row`.
    fn displaced_by_listed(&self, row: &BroadcastRow) -> Vec<Txid> {
        self.beside_in_payment(row, true)
            .into_iter()
            .filter(|(_, tracked)| *tracked)
            .map(|(other, _)| other)
            .collect()
    }

    fn beside_in_payment(&self, row: &BroadcastRow, later_too: bool) -> Vec<(Txid, bool)> {
        let rival = |other: &BroadcastRow| {
            other.txid != row.txid
                && (later_too || other.created_at < row.created_at)
                && other
                    .payments
                    .iter()
                    .any(|payment| row.payments.contains(payment))
                && other.tx.input.iter().any(|input| {
                    row.tx
                        .input
                        .iter()
                        .any(|spent| spent.previous_output == input.previous_output)
                })
        };
        let mut tracked: Vec<&BroadcastRow> = self
            .broadcasts
            .values()
            .filter(|other| rival(other))
            .collect();
        tracked.sort_by_key(|other| (other.created_at, other.txid));
        let mut retired: Vec<&BroadcastRow> = self
            .retired
            .values()
            .filter(|retired| !retired.dismissed)
            .map(|retired| &retired.row)
            .filter(|other| rival(other))
            .collect();
        retired.sort_by_key(|other| (other.created_at, other.txid));
        let tracked = tracked.into_iter().map(|other| (other.txid, true));
        tracked
            .chain(retired.into_iter().map(|other| (other.txid, false)))
            .collect()
    }

    /// The time a new transaction of `payments` is stored as created at: now, and later
    /// than every transaction the payments have, so that their order is the order they
    /// were made in whatever the clock did.
    fn created_at_for(&self, payments: &[Txid], now: u64) -> u64 {
        self.broadcasts
            .values()
            .chain(self.retired.values().map(|retired| &retired.row))
            .filter(|row| {
                row.payments
                    .iter()
                    .any(|payment| payments.contains(payment))
            })
            .map(|row| row.created_at.saturating_add(1))
            .fold(now, u64::max)
    }

    /// The error for a new payment that shares no input with `version`, a transaction of
    /// one of `open_payments`, the payments that are not settled. It names a transaction the app lists and can act
    /// on when the payment has one: never one a server lists, which belongs to a payment
    /// that is settled.
    fn refusal(
        &self,
        version: &BroadcastRow,
        tracked: bool,
        open_payments: &[Txid],
    ) -> OnchainWalletError {
        let unsettled = |row: &BroadcastRow| OnchainWalletError::UnsettledBroadcastPaysAddress {
            txid: row.txid.to_string(),
        };
        let dropped = |row: &BroadcastRow| OnchainWalletError::DroppedBroadcastPaysAddress {
            txid: row.txid.to_string(),
        };
        let listed = |row: &BroadcastRow| !row.confirmed && !row.conflicted;
        if tracked && listed(version) {
            return match version.state {
                OnchainBroadcastState::Unknown => unsettled(version),
                _ => dropped(version),
            };
        }
        let mut siblings: Vec<&BroadcastRow> = self
            .broadcasts
            .values()
            // A row of an open payment is never `Accepted`: that would settle the payment.
            .filter(|row| listed(row))
            .filter(|row| {
                row.payments.iter().any(|payment| {
                    version.payments.contains(payment) && open_payments.contains(payment)
                })
            })
            .collect();
        siblings.sort_by_key(|row| (row.created_at, row.txid));
        if let Some(awaited) = siblings
            .iter()
            .find(|row| row.state == OnchainBroadcastState::Unknown)
        {
            return unsettled(awaited);
        }
        match siblings.first() {
            Some(sibling) => dropped(sibling),
            None => dropped(version),
        }
    }

    /// The writes that forget which transactions a sync found the server without.
    pub(super) fn forget_misses(&self) -> Vec<BroadcastWrite> {
        let mut rows: Vec<&BroadcastRow> = self
            .broadcasts
            .values()
            .filter(|row| row.missed_at.is_some())
            .collect();
        rows.sort_by_key(|row| row.txid);
        rows.into_iter()
            .map(|row| {
                BroadcastWrite::Put(BroadcastRow {
                    missed_at: None,
                    ..row.clone()
                })
            })
            .collect()
    }

    /// The tracked transactions the wallets do not count and that are not marked dropped
    /// yet. A sync asks the server about each: the wallets' requests say nothing of one
    /// that another pending transaction of the wallet is in front of.
    pub(super) fn uncounted(&self, aggregate: &Aggregate) -> Vec<Txid> {
        let view = Counted::new(aggregate);
        self.broadcasts
            .values()
            .filter(|row| row.state != OnchainBroadcastState::Dropped)
            .filter(|row| {
                matches!(
                    tx_state(&view, &row.tx),
                    TxState::Evicted | TxState::Conflicted { confirmed: false }
                )
            })
            .map(|row| row.txid)
            .collect()
    }

    /// The coins of the tracked transactions that were handed to a server since a sync
    /// took its requests, each with the transaction that spends it.
    pub(super) fn spent_since(
        &self,
        planned: &HashMap<Txid, Tracked>,
    ) -> HashMap<OutPoint, HashSet<Txid>> {
        let mut spent: HashMap<OutPoint, HashSet<Txid>> = HashMap::new();
        let sent_since = self.broadcasts.values().filter(|row| {
            self.attempt_running(&row.txid)
                || planned.get(&row.txid).map(|tracked| tracked.attempts) != Some(row.attempts)
        });
        for row in sent_since {
            for input in &row.tx.input {
                spent
                    .entry(input.previous_output)
                    .or_default()
                    .insert(row.txid);
            }
        }
        spent
    }

    /// What a sync needs to know about each tracked transaction when it starts.
    pub(super) fn tracked(&self, aggregate: &Aggregate) -> HashMap<Txid, Tracked> {
        self.broadcasts
            .values()
            .map(|row| {
                let tracked = Tracked {
                    attempts: row.attempts,
                    script: lookup_script(aggregate, &row.tx),
                    parents: row
                        .tx
                        .input
                        .iter()
                        .map(|input| input.previous_output.txid)
                        .collect(),
                };
                (row.txid, tracked)
            })
            .collect()
    }
}

/// A tracked transaction as a sync saw it when it took its requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Tracked {
    /// How often it was handed to a server.
    pub attempts: u32,
    /// A script whose history at the server lists the transaction while the server has it.
    pub script: ScriptBuf,
    /// The transactions whose outputs it spends.
    pub parents: HashSet<Txid>,
}

/// The script a server is asked about `tx` by: one of the wallet's when it pays or spends
/// one, because the history of a recipient's script can be too long to judge by.
fn lookup_script(aggregate: &Aggregate, tx: &Transaction) -> ScriptBuf {
    if let Some(output) = tx
        .output
        .iter()
        .find(|output| is_ours(aggregate, &output.script_pubkey))
    {
        return output.script_pubkey.clone();
    }
    let spent = tx
        .input
        .iter()
        .filter_map(|input| known_txout(aggregate, input.previous_output))
        .find(|txout| is_ours(aggregate, &txout.script_pubkey));
    match (spent, tx.output.first()) {
        (Some(txout), _) => txout.script_pubkey,
        (None, Some(output)) => output.script_pubkey.clone(),
        (None, None) => ScriptBuf::new(),
    }
}

/// Where a transaction stands in the wallets' view of the chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxState {
    Confirmed,
    /// Unconfirmed and not displaced.
    Pending,
    /// Another transaction the wallets count spends one of its inputs.
    Conflicted {
        confirmed: bool,
    },
    /// Dropped from the mempool as far as the wallets know.
    Evicted,
}

/// The transaction `txid` as any account has it, counted or not.
fn any_tx(aggregate: &Aggregate, txid: Txid) -> Option<Arc<Transaction>> {
    aggregate
        .wallets()
        .values()
        .find_map(|wallet| wallet.tx_graph().get_tx(txid))
}

/// Where `tx` stands in `view`. A transaction the wallets do not count is conflicted when
/// one they count spends a coin of it or of a transaction it descends from: it cannot
/// confirm while that one stands.
fn tx_state(view: &Counted<'_>, tx: &Transaction) -> TxState {
    tx_state_at(view, tx, &mut HashSet::new())
}

/// [`tx_state`] of a transaction read from the wallets as they are now. Callers that ask
/// about several build one [`Counted`] and ask it.
fn state_of(aggregate: &Aggregate, tx: &Transaction) -> TxState {
    tx_state(&Counted::new(aggregate), tx)
}

fn tx_state_at(view: &Counted<'_>, tx: &Transaction, followed: &mut HashSet<Txid>) -> TxState {
    let aggregate = view.aggregate();
    let txid = tx.compute_txid();
    if view.confirmed_height(&txid).is_some() {
        return TxState::Confirmed;
    }
    if view.is_pending(&txid) {
        return TxState::Pending;
    }
    let mut conflicted = None;
    for wallet in aggregate.wallets().values() {
        for input in &tx.input {
            for spender in wallet.tx_graph().outspends(input.previous_output) {
                if *spender == txid || !view.counts(spender) {
                    continue;
                }
                let confirmed = view.confirmed_height(spender).is_some();
                conflicted = Some(conflicted.unwrap_or(false) || confirmed);
            }
        }
    }
    followed.insert(txid);
    for input in &tx.input {
        let parent = input.previous_output.txid;
        if view.counts(&parent)
            || followed.len() > MAX_UNCOUNTED_ANCESTORS
            || !followed.insert(parent)
        {
            continue;
        }
        let Some(parent_tx) = any_tx(aggregate, parent) else {
            continue;
        };
        if let TxState::Conflicted { confirmed } = tx_state_at(view, &parent_tx, followed) {
            conflicted = Some(conflicted.unwrap_or(false) || confirmed);
        }
    }
    if let Some(confirmed) = conflicted {
        return TxState::Conflicted { confirmed };
    }
    TxState::Evicted
}

/// Refuses a transaction the wallets do not count when an input of it is not an output of
/// a transaction they count. Putting it back would put its dropped parent back with it,
/// in front of whatever spends the parent's coins by now, and a server refuses a child
/// whose parent it does not have.
///
/// `ParentTransactionDropped` tells the app to send the parent again first, so it is the
/// answer only when the parent is a dropped entry of `sends` whose coins are still
/// there, which can be sent again. Any other parent the wallets do not count is gone:
/// replaced, dismissed, or never one of this wallet's broadcasts.
fn check_parents(
    view: &Counted<'_>,
    sends: &SendBook,
    tx: &Transaction,
) -> Result<(), OnchainWalletError> {
    for input in &tx.input {
        let parent = input.previous_output.txid;
        if view.counts(&parent) {
            continue;
        }
        let dropped = sends.broadcasts.get(&parent).is_some_and(|row| {
            row.state == OnchainBroadcastState::Dropped
                && !row.confirmed
                && tx_state(view, &row.tx) == TxState::Evicted
        });
        return Err(if dropped {
            OnchainWalletError::ParentTransactionDropped {
                parent_txid: parent.to_string(),
            }
        } else {
            OnchainWalletError::InputsAlreadySpent
        });
    }
    Ok(())
}

/// The height of the lowest block with a transaction that stands in the way of `tx`: one
/// that spends a coin of it or of a transaction it descends from. While that block is in
/// the chain `tx` cannot confirm. `None` when no confirmed transaction does.
fn conflict_height(view: &Counted<'_>, tx: &Transaction) -> Option<u32> {
    fn walk(
        view: &Counted<'_>,
        tx: &Transaction,
        followed: &mut HashSet<Txid>,
        lowest: &mut Option<u32>,
    ) {
        let aggregate = view.aggregate();
        let txid = tx.compute_txid();
        for wallet in aggregate.wallets().values() {
            for input in &tx.input {
                for spender in wallet.tx_graph().outspends(input.previous_output) {
                    if *spender == txid {
                        continue;
                    }
                    if let Some(height) = view.confirmed_height(spender) {
                        *lowest = Some(lowest.map_or(height, |lowest| lowest.min(height)));
                    }
                }
            }
        }
        followed.insert(txid);
        for input in &tx.input {
            let parent = input.previous_output.txid;
            if view.counts(&parent)
                || followed.len() > MAX_UNCOUNTED_ANCESTORS
                || !followed.insert(parent)
            {
                continue;
            }
            if let Some(parent_tx) = any_tx(aggregate, parent) {
                walk(view, &parent_tx, followed, lowest);
            }
        }
    }
    let mut lowest = None;
    walk(view, tx, &mut HashSet::new(), &mut lowest);
    lowest
}

/// Whether an account that knows `txid` holds it as dropped from the mempool.
fn was_evicted(aggregate: &Aggregate, txid: Txid) -> bool {
    aggregate.wallets().values().any(|wallet| {
        let graph = wallet.tx_graph();
        match (graph.get_last_evicted(txid), graph.get_tx_node(txid)) {
            (Some(evicted), Some(node)) => evicted >= node.last_seen.unwrap_or(0),
            _ => false,
        }
    })
}

/// The output `outpoint` names, when some account knows it.
fn known_txout(aggregate: &Aggregate, outpoint: OutPoint) -> Option<TxOut> {
    aggregate
        .wallets()
        .values()
        .find_map(|wallet| wallet.tx_graph().get_txout(outpoint).cloned())
}

fn is_ours(aggregate: &Aggregate, script: &ScriptBuf) -> bool {
    aggregate
        .wallets()
        .values()
        .any(|wallet| wallet.is_mine(script.clone()))
}

fn is_our_change(aggregate: &Aggregate, script: &ScriptBuf) -> bool {
    aggregate.wallets().values().any(|wallet| {
        wallet
            .derivation_of_spk(script.clone())
            .is_some_and(|(keychain, _)| keychain == KeychainKind::Internal)
    })
}

fn fee_rate(rate: OnchainFeeRate) -> Result<FeeRate, OnchainWalletError> {
    if rate.sat_per_kwu < MIN_FEE_RATE_SAT_PER_KWU {
        return Err(OnchainWalletError::FeeRateTooLow {
            min_sat_per_kwu: MIN_FEE_RATE_SAT_PER_KWU,
        });
    }
    if rate.sat_per_kwu > MAX_FEE_RATE_SAT_PER_KWU {
        return Err(OnchainWalletError::FeeRateTooHigh {
            max_sat_per_kwu: MAX_FEE_RATE_SAT_PER_KWU,
        });
    }
    Ok(FeeRate::from_sat_per_kwu(rate.sat_per_kwu))
}

fn parse_txid(txid: &str) -> Result<Txid, OnchainWalletError> {
    txid.trim()
        .parse()
        .map_err(|_| OnchainWalletError::invalid_input("the txid is not valid"))
}

fn parse_outpoints(outpoints: &[OnchainOutPoint]) -> Result<Vec<OutPoint>, OnchainWalletError> {
    let mut parsed = Vec::with_capacity(outpoints.len());
    for outpoint in outpoints {
        let outpoint = OutPoint::new(parse_txid(&outpoint.txid)?, outpoint.vout);
        if parsed.contains(&outpoint) {
            return Err(OnchainWalletError::invalid_input(
                "an output is chosen twice",
            ));
        }
        parsed.push(outpoint);
    }
    Ok(parsed)
}

/// A server's estimate in BTC per 1000 vbytes as a rate, or `None` when it is no usable
/// number. An estimate below what nodes relay is raised to that.
pub(in super::super) fn rate_from_btc_per_kvb(estimate: f64) -> Option<OnchainFeeRate> {
    if !estimate.is_finite() || estimate <= 0.0 {
        return None;
    }
    // 1 BTC/kvB is 100,000,000 sats per 4,000 weight units.
    let sat_per_kwu = (estimate * 25_000_000.0).ceil();
    if sat_per_kwu > MAX_FEE_RATE_SAT_PER_KWU as f64 {
        return None;
    }
    Some(OnchainFeeRate {
        sat_per_kwu: (sat_per_kwu as u64).max(MIN_FEE_RATE_SAT_PER_KWU),
    })
}

/// The rate a child of `child_weight` must pay so that it and its parent together pay
/// `target` sat/kwu. Never below `target`: a parent that already pays more does not make its
/// child cheaper to relay.
pub(in super::super) fn cpfp_child_rate(
    parent_fee: u64,
    parent_weight: u64,
    child_weight: u64,
    target: u64,
) -> u64 {
    if child_weight == 0 {
        return target;
    }
    let package_weight = u128::from(parent_weight) + u128::from(child_weight);
    let package_fee = (u128::from(target) * package_weight).div_ceil(1000);
    let own_fee = (u128::from(target) * u128::from(child_weight)).div_ceil(1000);
    let child_fee = package_fee
        .saturating_sub(u128::from(parent_fee))
        .max(own_fee);
    u64::try_from((child_fee * 1000).div_ceil(u128::from(child_weight))).unwrap_or(u64::MAX)
}

/// An unconfirmed transaction above a child, with the unconfirmed transactions it spends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in super::super) struct Ancestor {
    pub txid: Txid,
    pub fee: u64,
    pub weight: u64,
    pub parents: Vec<Txid>,
}

/// The fee and weight of the `ancestors` a child has to lift to `target` sat/kwu: those a
/// miner would not take without it.
///
/// A miner takes a transaction together with the unconfirmed transactions it spends from,
/// the set that pays the highest rate first. An ancestor whose own set pays `target` is
/// mined without the child's help and takes that set's fee with it, so counting it would
/// leave the others short of the target. Such sets are taken out, the best paid first,
/// until none of what is left pays the target on its own.
pub(in super::super) fn left_to_lift(ancestors: &[Ancestor], target: u64) -> (u64, u64) {
    let mut left: HashMap<Txid, &Ancestor> = ancestors
        .iter()
        .map(|ancestor| (ancestor.txid, ancestor))
        .collect();
    loop {
        // (fee, weight, txid, members) of the set that pays the most per weight.
        let mut best: Option<(u128, u128, Txid, Vec<Txid>)> = None;
        for ancestor in left.values() {
            let mut members = vec![ancestor.txid];
            let mut seen: HashSet<Txid> = HashSet::from([ancestor.txid]);
            let mut at = 0;
            while let Some(member) = members.get(at).and_then(|txid| left.get(txid)) {
                for parent in &member.parents {
                    if left.contains_key(parent) && seen.insert(*parent) {
                        members.push(*parent);
                    }
                }
                at += 1;
            }
            let (fee, weight) = members.iter().filter_map(|txid| left.get(txid)).fold(
                (0u128, 0u128),
                |(fee, weight), member| {
                    (
                        fee + u128::from(member.fee),
                        weight + u128::from(member.weight),
                    )
                },
            );
            if fee * 1000 < u128::from(target) * weight {
                continue;
            }
            let better = match &best {
                None => true,
                Some((best_fee, best_weight, best_txid, _)) => {
                    let (ours, theirs) = (fee * best_weight, best_fee * weight);
                    ours > theirs || (ours == theirs && ancestor.txid < *best_txid)
                }
            };
            if better {
                best = Some((fee, weight, ancestor.txid, members));
            }
        }
        match best {
            Some((_, _, _, members)) => {
                for txid in members {
                    left.remove(&txid);
                }
            }
            None => break,
        }
    }
    left.values().fold((0, 0), |(fee, weight), ancestor| {
        (
            u64::saturating_add(fee, ancestor.fee),
            u64::saturating_add(weight, ancestor.weight),
        )
    })
}

/// What a signed transaction is checked against before it may be broadcast: the layout it
/// was signed from.
struct Expect<'a> {
    /// The outputs the caller asked for, each once.
    payments: &'a [TxOut],
    /// The inputs, all of them and no other.
    inputs: &'a [OutPoint],
    /// The only other output there may be.
    remainder: &'a ScriptBuf,
    /// Whether the remainder output must be there (a send of everything, a child) or may be
    /// left out when it would be dust (change).
    remainder_required: bool,
    /// Whether the remainder must pay this wallet (change) or pays where the caller said.
    remainder_ours: bool,
    rate: FeeRate,
}

/// [`Expect`] with owned parts, for the tests.
#[cfg(test)]
pub(in super::super) struct VerifyForTest {
    pub payments: Vec<TxOut>,
    pub inputs: Vec<OutPoint>,
    pub remainder: ScriptBuf,
    pub remainder_required: bool,
    pub remainder_ours: bool,
}

/// Coins a send of everything did not spend, because each costs more in fee than it holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LeftOut {
    count: u32,
    sats: u64,
}

/// A transaction laid out from one list of inputs. A fee quote reads it; a send signs it
/// and checks the signed transaction against it.
struct Draft {
    inputs: Vec<Coin>,
    payments: Vec<TxOut>,
    plan: Plan,
    remainder: ScriptBuf,
    remainder_required: bool,
    remainder_ours: bool,
    rate: FeeRate,
    kind: OnchainBroadcastKind,
    /// The transaction this one replaces.
    replaces: Option<Txid>,
    /// The inputs no other transaction spends yet, which are held for this one.
    held: Vec<OutPoint>,
    /// The change address the transaction takes, revealed when it is recorded.
    change: Option<(OnchainWalletAccount, u32)>,
    left_out: LeftOut,
}

impl Draft {
    /// What goes to the recipient: the payments, or all that is left after the fee.
    fn recipient_amount(&self) -> u64 {
        if self.payments.is_empty() {
            self.plan.remainder.map_or(0, |(_, value)| value)
        } else {
            self.payments
                .iter()
                .map(|payment| payment.value.to_sat())
                .fold(0, u64::saturating_add)
        }
    }

    fn check_weight(&self) -> Result<(), OnchainWalletError> {
        if self.plan.weight > MAX_STANDARD_TX_WEIGHT {
            return Err(OnchainWalletError::TransactionTooLarge);
        }
        Ok(())
    }
}

/// A built and signed transaction that passed [`verify_built`].
struct Built {
    tx: Transaction,
    fee_sats: u64,
    recipient_amount_sats: u64,
    kind: OnchainBroadcastKind,
    replaces: Option<Txid>,
    held: Vec<OutPoint>,
    change: Option<(OnchainWalletAccount, u32)>,
    left_out: LeftOut,
}

/// Checks the signed transaction against the layout it was signed from, reading it on its
/// own: a bug in laying out or signing fails here instead of on the chain. Returns the fee
/// and what the recipient gets.
fn verify_built(
    aggregate: &Aggregate,
    tx: &Transaction,
    expect: &Expect<'_>,
) -> Result<(u64, u64), OnchainWalletError> {
    let fail = OnchainWalletError::verification;
    let weight = tx.weight().to_wu();
    if weight > MAX_STANDARD_TX_WEIGHT {
        return Err(OnchainWalletError::TransactionTooLarge);
    }
    if tx.input.is_empty() || tx.output.is_empty() {
        return Err(fail("no inputs or no outputs"));
    }
    if tx.version != bitcoin::transaction::Version::TWO {
        return Err(fail("unexpected version"));
    }
    // A lock time past the tip would keep the transaction out of the next block. The
    // accounts can be at different heights (one added since the last sync is at 0), and the
    // transaction carries the height of the highest.
    if !tx.lock_time.is_block_height() || tx.lock_time.to_consensus_u32() > tip_height(aggregate) {
        return Err(fail("lock time is past the chain tip"));
    }

    let mut spent = HashSet::new();
    let mut input_total = 0u64;
    for input in &tx.input {
        if !spent.insert(input.previous_output) {
            return Err(fail("an input is spent twice"));
        }
        let prevout = known_txout(aggregate, input.previous_output)
            .ok_or_else(|| fail("an input is not a known output"))?;
        if !is_ours(aggregate, &prevout.script_pubkey) {
            return Err(fail("an input is not this wallet's"));
        }
        if input.witness.is_empty() && input.script_sig.is_empty() {
            return Err(fail("an input is not signed"));
        }
        // Every send can be replaced with a higher fee.
        if input.sequence != bitcoin::Sequence::ENABLE_RBF_NO_LOCKTIME {
            return Err(fail("an input does not signal replace-by-fee"));
        }
        input_total = input_total
            .checked_add(prevout.value.to_sat())
            .ok_or_else(|| fail("input values overflow"))?;
    }
    let expected: HashSet<OutPoint> = expect.inputs.iter().copied().collect();
    if expected != spent || expect.inputs.len() != tx.input.len() {
        return Err(fail(
            "the inputs are not the ones the transaction was laid out with",
        ));
    }

    let mut output_total = 0u64;
    for output in &tx.output {
        if output.value < output.script_pubkey.minimal_non_dust() {
            return Err(fail("an output is below the dust limit"));
        }
        output_total = output_total
            .checked_add(output.value.to_sat())
            .ok_or_else(|| fail("output values overflow"))?;
    }
    let fee = input_total
        .checked_sub(output_total)
        .ok_or_else(|| fail("outputs exceed inputs"))?;

    // Each payment must be there once; what is left over can only be the remainder.
    let mut unmatched: Vec<&TxOut> = tx.output.iter().collect();
    let mut paid = 0u64;
    for payment in expect.payments {
        let position = unmatched
            .iter()
            .position(|output| *output == payment)
            .ok_or_else(|| fail("a payment output is missing or has another amount"))?;
        unmatched.swap_remove(position);
        paid = paid.saturating_add(payment.value.to_sat());
    }
    let remainder = match unmatched.as_slice() {
        [] => None,
        [output] => Some(*output),
        _ => return Err(fail("unexpected outputs")),
    };
    if let Some(output) = remainder {
        if output.script_pubkey != *expect.remainder {
            return Err(fail(
                "an extra output does not pay where the remainder goes",
            ));
        }
        if expect.remainder_ours && !is_ours(aggregate, &output.script_pubkey) {
            return Err(fail("an extra output is not this wallet's"));
        }
    } else if expect.remainder_required {
        return Err(fail("the output for the remainder is missing"));
    }

    // The fee: no less than the rate asked for and than nodes relay, and no more than the
    // rate plus what a change output too small to make leaves to the miner.
    let vsize = weight.div_ceil(4);
    if u128::from(fee) * 1000 < u128::from(expect.rate.to_sat_per_kwu()) * u128::from(weight)
        || fee < vsize
    {
        return Err(fail("the fee is below the rate asked for"));
    }
    // The ceiling is worked out here from the signed transaction alone, with none of the
    // code that laid the transaction out: an error there must not move both sides.
    // The fee was set for signatures of the largest size; real ones are a little smaller.
    let rate = u128::from(expect.rate.to_sat_per_kwu());
    let padded = u128::from(weight) + 16 * tx.input.len() as u128 + 16;
    // A replacement has no other ceiling: when what it replaces asks for more than the
    // rate gives, it is not built.
    let mut ceiling = (rate * padded).div_ceil(1000) + 2;
    if remainder.is_none() {
        // Change too small for an output went to the miner: less than the smallest
        // output the script may have plus the fee of that output, its value, the length
        // of its script and the script.
        let output_wu = 4 * (8 + 1 + expect.remainder.len() as u128);
        ceiling += u128::from(expect.remainder.minimal_non_dust().to_sat())
            + (rate * output_wu).div_ceil(1000);
    }
    if u128::from(fee) > ceiling {
        return Err(fail("the fee is above the rate asked for"));
    }
    let recipient_amount = match remainder {
        Some(output) if expect.payments.is_empty() => output.value.to_sat(),
        _ => paid,
    };
    Ok((fee, recipient_amount))
}

/// The tip-most transaction the wallets count that spends, directly or through others, an
/// output of `tx`.
fn last_descendant(aggregate: &Aggregate, tx: &Transaction) -> Option<Txid> {
    let view = Counted::new(aggregate);
    let mut found = None;
    let mut seen = HashSet::new();
    let mut queue = vec![(tx.compute_txid(), tx.output.len())];
    while let Some((txid, outputs)) = queue.pop() {
        for vout in 0..outputs {
            let outpoint = OutPoint::new(txid, u32::try_from(vout).unwrap_or(u32::MAX));
            for wallet in aggregate.wallets().values() {
                for spender in wallet.tx_graph().outspends(outpoint) {
                    if seen.contains(spender) || !view.counts(spender) {
                        continue;
                    }
                    let Some(child) = any_tx(aggregate, *spender) else {
                        continue;
                    };
                    seen.insert(*spender);
                    found = Some(*spender);
                    queue.push((*spender, child.output.len()));
                }
            }
        }
    }
    found
}

/// The unconfirmed transactions that come before a transaction being laid out. Nodes relay
/// a transaction with at most 24 unconfirmed ones before it, and only when none of those
/// has 24 after it already.
struct Chain<'a, 'b> {
    view: &'b Counted<'a>,
    before: HashSet<Txid>,
}

impl<'a, 'b> Chain<'a, 'b> {
    fn new(view: &'b Counted<'a>) -> Self {
        Self {
            view,
            before: HashSet::new(),
        }
    }

    /// Adds a coin of the transaction `txid` when the chain has room for what comes
    /// before it. Without room nothing changes.
    fn take(&mut self, txid: Txid) -> bool {
        if !self.view.is_pending(&txid) || self.before.contains(&txid) {
            return true;
        }
        let aggregate = self.view.aggregate();
        let mut added = HashSet::from([txid]);
        let mut queue = vec![txid];
        while let Some(next) = queue.pop() {
            let Some(tx) = any_tx(aggregate, next) else {
                continue;
            };
            for input in &tx.input {
                let parent = input.previous_output.txid;
                if !self.view.is_pending(&parent)
                    || self.before.contains(&parent)
                    || !added.insert(parent)
                {
                    continue;
                }
                if self.before.len() + added.len() >= MAX_PACKAGE_ANCESTORS {
                    return false;
                }
                queue.push(parent);
            }
        }
        if self.before.len() + added.len() >= MAX_PACKAGE_ANCESTORS
            || added
                .iter()
                .any(|ancestor| self.descendants(*ancestor) + 2 > MAX_PACKAGE_ANCESTORS)
        {
            return false;
        }
        self.before.extend(added);
        true
    }

    fn take_all(&mut self, coins: &[Coin]) -> Result<(), OnchainWalletError> {
        for coin in coins {
            if !self.take(coin.outpoint.txid) {
                return Err(OnchainWalletError::TooManyUnconfirmedAncestors);
            }
        }
        Ok(())
    }

    /// How many transactions the wallets count that spend from `txid`, directly or
    /// through others, counted up to the limit.
    fn descendants(&self, txid: Txid) -> usize {
        let aggregate = self.view.aggregate();
        let mut seen: HashSet<Txid> = HashSet::new();
        let mut queue = vec![txid];
        while let Some(next) = queue.pop() {
            let Some(tx) = any_tx(aggregate, next) else {
                continue;
            };
            for vout in 0..tx.output.len() {
                let outpoint = OutPoint::new(next, u32::try_from(vout).unwrap_or(u32::MAX));
                for wallet in aggregate.wallets().values() {
                    for spender in wallet.tx_graph().outspends(outpoint) {
                        if self.view.counts(spender) && seen.insert(*spender) {
                            if seen.len() >= MAX_PACKAGE_ANCESTORS {
                                return seen.len();
                            }
                            queue.push(*spender);
                        }
                    }
                }
            }
        }
        seen.len()
    }
}

/// The transactions this wallet handed out that a node may still hold: every stored one
/// that is not in a block and did not lose to one that is. A dismissed one counts too: the
/// wallet gave it up, a node that kept it did not. `also` is a transaction without a
/// stored row, with its fee: one being replaced that this wallet did not broadcast.
///
/// Where a transaction stands is asked of `view`, for tracked and retired rows alike: a
/// retired row keeps no record of it, and a tracked row's is as old as the last sync.
fn rivals(state: &WalletState, view: &Counted<'_>, also: Option<(&Transaction, u64)>) -> Rivals {
    Rivals::new(
        state
            .sends
            .broadcasts
            .values()
            .chain(state.sends.retired.values().map(|retired| &retired.row))
            .filter(|row| {
                !matches!(
                    tx_state(view, &row.tx),
                    TxState::Confirmed | TxState::Conflicted { confirmed: true }
                )
            })
            .map(|row| (row.tx.as_ref(), row.fee_sats))
            .chain(also),
    )
}

/// The unconfirmed transactions `inputs` come from, back to the confirmed ones, and the
/// coins those spend. A stored transaction on one of those coins is in no mempool that
/// has the inputs.
fn standing_on(view: &Counted<'_>, inputs: &[Coin]) -> Beside {
    let mut beside = Beside::default();
    let mut queue: Vec<Txid> = inputs.iter().map(|coin| coin.outpoint.txid).collect();
    while let Some(txid) = queue.pop() {
        if beside.ancestors.len() > MAX_UNCOUNTED_ANCESTORS {
            break;
        }
        if !view.is_pending(&txid) || !beside.ancestors.insert(txid) {
            continue;
        }
        if let Some(tx) = any_tx(view.aggregate(), txid) {
            for input in &tx.input {
                beside.coins.insert(input.previous_output);
                queue.push(input.previous_output.txid);
            }
        }
    }
    beside
}

/// `draft` at `rate`, or `ReplacementFeeTooLow` with a rate at which it lays a transaction
/// out when at `rate` the rivals on its coins ask for more. A draft answers that with
/// the rate it would have needed. At that rate it can come out with other coins or
/// without change, and need a little more, so it is asked again at each rate a refusal
/// names until it is made at one.
///
/// The rate named is one the draft was made at, or after [`MAX_RATE_ROUNDS`] refusals
/// the last rate tried, at which it was refused too: the caller that asks again at it
/// goes on from there. It is not always the lowest rate the draft can be made at: which
/// coins a draft takes depends on the rate, and a rate below the one a refusal names
/// can work with other coins.
///
/// The wallet never pays more than the rate it was asked for: the caller gets
/// `ReplacementFeeTooLow` with this rate, and asks again. When the draft fails for another
/// reason at a rate it named, that reason is the answer: no rate would have helped.
fn at_asked_rate(
    rate: FeeRate,
    draft: impl Fn(FeeRate) -> Result<Draft, OnchainWalletError>,
) -> Result<Draft, OnchainWalletError> {
    let mut at = rate.to_sat_per_kwu();
    let mut made = draft(rate);
    for _ in 0..MAX_RATE_ROUNDS {
        let Err(OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu }) = made else {
            break;
        };
        at = min_sat_per_kwu.max(at.saturating_add(1));
        if at > MAX_FEE_RATE_SAT_PER_KWU {
            return Err(OnchainWalletError::FeeRateTooHigh {
                max_sat_per_kwu: MAX_FEE_RATE_SAT_PER_KWU,
            });
        }
        made = draft(FeeRate::from_sat_per_kwu(at));
    }
    match made {
        Ok(_) | Err(OnchainWalletError::ReplacementFeeTooLow { .. })
            if at != rate.to_sat_per_kwu() =>
        {
            Err(OnchainWalletError::ReplacementFeeTooLow {
                min_sat_per_kwu: at,
            })
        }
        made => made,
    }
}

/// The height of the account that is furthest along.
fn tip_height(aggregate: &Aggregate) -> u32 {
    aggregate
        .wallets()
        .values()
        .map(|wallet| wallet.latest_checkpoint().height())
        .max()
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
struct PreparedSummary {
    txid: Txid,
    inputs: Vec<OutPoint>,
    recipient_amount_sats: u64,
    mining_fee_sats: u64,
    weight_units: u64,
    fee_rate: OnchainFeeRate,
    left_out: LeftOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreparedStatus {
    Ready,
    Broadcasting,
    Broadcast,
    Cancelled,
}

/// A send that is built and signed but not broadcast. Named after ldk-node's
/// `PreparedOnchainSend`.
///
/// It holds its coins: no other send spends them until this one is broadcast or cancelled.
/// Dropping it cancels it, and so does the wallet after ten minutes.
#[derive(uniffi::Object)]
pub struct PreparedOnchainSend {
    wallet: Arc<OnchainWallet>,
    id: u64,
    summary: PreparedSummary,
    status: Mutex<PreparedStatus>,
}
