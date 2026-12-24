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
//! the side writes queued for them and the broadcast rows go out in one store transaction,
//! so no part of a change reaches the disk without the rest.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use bdk_chain::ChainPosition;
use bdk_wallet::{KeychainKind, LocalOutput};
use bitcoin::psbt::Psbt;
use bitcoin::{Address, Amount, FeeRate, OutPoint, ScriptBuf, Transaction, TxOut, Txid};

use super::super::electrum::{needs_reconnect, BroadcastReply, Broadcaster, Listing};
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
    now_secs, output_total, transaction_fee, Aggregate, OnchainWallet, WalletState,
    MAX_DERIVATION_INDEX, MAX_WALLET_OUTPUT_SATS,
};
use crate::ffi_guard::{catch_panic, lock_or_recover};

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
/// [`MISS_GAP_SECS`] or a new block.
pub(super) const DEFAULT_MISSES_BEFORE_DROP: u32 = 2;
/// How far apart two syncs that miss a transaction have to be for the second to drop it,
/// unless a block came in between. A server that was restarted has its mempool back by
/// then, or has a new block to show for the time.
const MISS_GAP_SECS: u64 = 60;
/// How long a broadcast with no known outcome must be untouched before it can be
/// dismissed: two weeks, after which nodes drop an unconfirmed transaction by default.
pub(super) const DEFAULT_UNKNOWN_DISMISS_AGE_SECS: u64 = 14 * 24 * 60 * 60;
/// How many confirmations a broadcast's row is kept for, so that a reorg that takes the
/// transaction out of its block finds it tracked.
const CONFIRMATIONS_KEPT: u32 = 6;
/// How many tracked transactions one sync asks the server about. The others wait for the
/// next sync, which starts where this one ended.
pub(super) const MAX_LOOKUPS_PER_SYNC: usize = 20;
/// How far back a chain of transactions the wallets do not count is followed.
const MAX_UNCOUNTED_ANCESTORS: usize = 64;
/// How many unconfirmed ancestors of a parent a CPFP rate looks at. Nodes relay at most 25.
const MAX_PACKAGE_ANCESTORS: usize = 25;
/// How often a sync works the rows out again after taking a transaction out brought
/// another one back.
const MAX_SETTLE_ROUNDS: usize = 8;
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
    /// The tracked transactions a sync found the server without, each with when that was.
    /// A sync drops one only when an earlier sync missed it too, long enough before.
    missed: HashMap<Txid, Miss>,
    /// Row changes a failed write left behind. They go out with the next write, in order.
    unwritten: Vec<BroadcastWrite>,
    /// How many broadcasts are handing each transaction to a server right now. A count,
    /// because a rebroadcast can start while the first broadcast still waits.
    in_flight: HashMap<Txid, u32>,
    /// What sends did to the wallets' view that no stored write covers yet.
    unreported: Vec<SendEffect>,
    #[cfg(test)]
    reported_for_test: Vec<SendEffect>,
}

/// The first sync that found the server without a tracked transaction.
#[derive(Debug, Clone, Copy)]
struct Miss {
    at: u64,
    /// The height of the chain then.
    tip: u32,
}

/// [`SendBook::mark`].
struct Mark {
    broadcasts: HashMap<Txid, BroadcastRow>,
    retired: HashMap<Txid, RetiredRow>,
    unwritten: usize,
    unreported: usize,
}

/// [`SendBook::unsettled_payments_to`].
#[derive(Default)]
struct Unsettled<'a> {
    /// The payments, by the txid of the first transaction of each.
    payments: Vec<Txid>,
    /// Their transactions, in the order a coin is taken for each.
    versions: Vec<(&'a BroadcastRow, bool)>,
}

/// A change a send made to which transactions the wallets count. Each is handed to
/// [`OnchainWallet::commit`] with the change sets that hold it, so that events for them can
/// be written in the same store transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SendEffect {
    /// The wallets count `txid` as pending now.
    Added { txid: Txid },
    /// `by` took the place of the pending transaction `replaced`.
    Replaced { replaced: Txid, by: Txid },
    /// The wallets stopped counting `txid`, which a server refused. `restored` is the
    /// transaction it had replaced, which counts again.
    Evicted { txid: Txid, restored: Option<Txid> },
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
            missed: HashMap::new(),
            unwritten: Vec::new(),
            in_flight: HashMap::new(),
            unreported: Vec::new(),
            #[cfg(test)]
            reported_for_test: Vec::new(),
        }
    }

    fn release(&mut self, id: u64) {
        self.reserved.retain(|_, holder| *holder != id);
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

    /// Where the rows stand, to put them back when a write fails.
    fn mark(&self) -> Mark {
        Mark {
            broadcasts: self.broadcasts.clone(),
            retired: self.retired.clone(),
            unwritten: self.unwritten.len(),
            unreported: self.unreported.len(),
        }
    }

    /// Puts the rows back as they were at `mark`: a write that failed stored none of what
    /// came after it.
    fn rewind(&mut self, mark: Mark) {
        self.broadcasts = mark.broadcasts;
        self.retired = mark.retired;
        self.unwritten.truncate(mark.unwritten);
        self.unreported.truncate(mark.unreported);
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

    /// The tracked transactions that cannot confirm beside `row`, which a server lists,
    /// and that the app can do nothing with: the ones of its payments that spend one of
    /// its coins, made before it or after it, except its own fee bumps. A follow-up send
    /// that was lost on its way is one made after: it cannot be sent again over `row`.
    fn displaced_by_listed(&self, row: &BroadcastRow) -> Vec<Txid> {
        self.beside_in_payment(row, true)
            .into_iter()
            .filter(|(other, tracked)| *tracked && !self.bumps(other, &row.txid))
            .map(|(other, _)| other)
            .collect()
    }

    /// Whether `txid` is a fee bump of `original`, or a bump of one. Such a transaction
    /// stays listed when a server lost it and lists the original: sending it again
    /// replaces the original, which is what the user asked for.
    fn bumps(&self, txid: &Txid, original: &Txid) -> bool {
        let mut at = *txid;
        // A chain of bumps is as long as the rows at most.
        for _ in 0..=self.broadcasts.len().saturating_add(self.retired.len()) {
            match self.version(&at).and_then(|row| row.replaces) {
                Some(replaced) if replaced == *original => return true,
                Some(replaced) => at = replaced,
                None => return false,
            }
        }
        false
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

    /// Forgets which transactions a sync found the server without.
    pub(super) fn forget_misses(&mut self) {
        self.missed.clear();
    }

    /// The tracked transactions the wallets do not count and that are not marked dropped
    /// yet, and those no loaded account knows, dropped or not. A sync asks the server
    /// about each: the wallets' requests say nothing of one that another pending
    /// transaction of the wallet is in front of, and nothing at all of one whose account
    /// was unloaded, which only the server's answer settles.
    pub(super) fn uncounted(&self, aggregate: &Aggregate) -> Vec<Txid> {
        let view = Counted::new(aggregate);
        self.broadcasts
            .values()
            .filter(|row| match tx_state(&view, &row.tx) {
                TxState::Evicted | TxState::Conflicted { confirmed: false } => {
                    row.state != OnchainBroadcastState::Dropped
                }
                TxState::NotKnown => true,
                _ => false,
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
    /// Known, but dropped from the mempool as far as the wallets know.
    Evicted,
    /// No loaded account has it.
    NotKnown,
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
    if any_tx(aggregate, txid).is_some() {
        TxState::Evicted
    } else {
        TxState::NotKnown
    }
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
    /// The fee of the transaction this one replaces.
    replaced_fee: Option<u64>,
}

/// [`Expect`] with owned parts, for the tests.
#[cfg(test)]
pub(in super::super) struct VerifyForTest {
    pub payments: Vec<TxOut>,
    pub inputs: Vec<OutPoint>,
    pub remainder: ScriptBuf,
    pub remainder_required: bool,
    pub remainder_ours: bool,
    pub replaced_fee: Option<u64>,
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
    /// The fees of the transactions a node may hold that spend one of the inputs: the one
    /// this replaces, and any other this wallet handed out. The fee at `rate` covers them
    /// and the transaction's own relay, or there is no draft.
    replaced_fee: Option<u64>,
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
    if let Some(replaced_fee) = expect.replaced_fee {
        // A replacement pays for its own relay on top of what it replaces.
        if fee < replaced_fee.saturating_add(vsize) {
            return Err(fail("the fee is below what a replacement must pay"));
        }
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

/// The lowest rate at which `draft` lays a transaction out, when at `rate` the rivals on
/// its coins ask for more: a draft answers that with the rate it would have needed, and
/// at that rate it can come out with other coins or without change, and need a little
/// more or less. Asked again here until the rate named is one the draft is made at.
///
/// That rate is not always the lowest. Which coins a draft takes depends on the rate: at
/// a higher one a small coin drops out as not worth its fee and takes its rival with it,
/// change too small to make goes to the fee, and a set of coins that pays what its rivals
/// ask at one rate no longer holds the amount at the next. So the rates on a ladder of
/// eighths between the rate asked for and the one found are tried too, each with the
/// rates its refusals name, and then the rates between the lowest that worked and the
/// step below it. A rate at which the draft is made only in a window narrower than a
/// step of the ladder can be missed.
///
/// The wallet never pays more than the rate it was asked for: the caller gets
/// `ReplacementFeeTooLow` with this rate, and asks again. When the draft fails for another
/// reason at the rate it named, that reason is the answer: no rate would have helped.
fn at_asked_rate(
    rate: FeeRate,
    draft: impl Fn(FeeRate) -> Result<Draft, OnchainWalletError>,
) -> Result<Draft, OnchainWalletError> {
    let first = draft(rate);
    let Err(OnchainWalletError::ReplacementFeeTooLow {
        min_sat_per_kwu: named,
    }) = first
    else {
        return first;
    };
    let made = |rate: u64| draft(FeeRate::from_sat_per_kwu(rate)).is_ok();
    // From `at` up through the rates the refusals name, below `ceiling`: the rate
    // reached, and whether the draft is made at it.
    let follow = |mut at: u64, ceiling: u64| -> Result<(u64, bool), OnchainWalletError> {
        for _ in 0..MAX_RATE_ROUNDS {
            if at >= ceiling {
                break;
            }
            match draft(FeeRate::from_sat_per_kwu(at)) {
                Ok(_) => return Ok((at, true)),
                Err(OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu }) => {
                    at = min_sat_per_kwu.max(at.saturating_add(1));
                }
                Err(other) => return Err(other),
            }
        }
        Ok((at, false))
    };
    let (mut best, found) = follow(named, MAX_FEE_RATE_SAT_PER_KWU.saturating_add(1))?;
    if best > MAX_FEE_RATE_SAT_PER_KWU {
        return Err(OnchainWalletError::FeeRateTooHigh {
            max_sat_per_kwu: MAX_FEE_RATE_SAT_PER_KWU,
        });
    }
    if !found {
        return Err(OnchainWalletError::ReplacementFeeTooLow {
            min_sat_per_kwu: best,
        });
    }
    // The ladder is the same whatever rate was asked for, so a call asked again at a
    // rate on the way up looks at the same rates above it.
    let asked = rate.to_sat_per_kwu();
    let mut below = asked;
    let mut step = MIN_FEE_RATE_SAT_PER_KWU;
    while step < best {
        if step > asked {
            match draft(FeeRate::from_sat_per_kwu(step)) {
                Ok(_) => {
                    best = step;
                    break;
                }
                Err(OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu }) => {
                    let hint = min_sat_per_kwu.max(step.saturating_add(1));
                    if let Ok((at, true)) = follow(hint, best) {
                        best = at;
                    }
                    below = step;
                }
                // Not made at this rate for another reason: a rate above it may do.
                Err(_) => below = step,
            }
        }
        step = step.saturating_add(step / 8).saturating_add(1);
    }
    // Not made at `below`, made at `best`: halved until they are one apart.
    while best.saturating_sub(below) > 1 {
        let middle = below + (best - below) / 2;
        if made(middle) {
            best = middle;
        } else {
            below = middle;
        }
    }
    Err(OnchainWalletError::ReplacementFeeTooLow {
        min_sat_per_kwu: best,
    })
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

impl OnchainWallet {
    // ── Coins ───────────────────────────────────────────────────────────

    /// Drops prepared sends past their time and frees their coins.
    fn purge_expired(&self, state: &mut WalletState) {
        self.forget_freed(state);
        let now = now_secs();
        let expired: Vec<u64> = state
            .sends
            .prepared
            .iter()
            .filter(|(_, prepared)| self.is_expired(prepared, now))
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            Self::discard_prepared(state, id);
        }
    }

    /// Forgets the prepared sends whose objects were freed.
    fn forget_freed(&self, state: &mut WalletState) {
        let freed = std::mem::take(&mut *self.freed_sends());
        for id in freed {
            Self::discard_prepared(state, id);
        }
    }

    fn is_expired(&self, prepared: &Prepared, now: u64) -> bool {
        let ttl = self.prepared_ttl_secs.load(Ordering::Acquire);
        !prepared.dispatching && now.saturating_sub(prepared.created_at) >= ttl
    }

    /// Whether a built transaction holds `outpoint`. Every call that asks first drops the
    /// prepared sends that expired or were freed ([`Self::purge_expired`]), once: a send
    /// that expires or is freed while the call runs holds its coins to the end of it, so
    /// the call sees each coin as held or free throughout.
    fn is_held(state: &WalletState, outpoint: &OutPoint) -> bool {
        state.sends.reserved.contains_key(outpoint)
    }

    /// Runs `work`, which only reads, on the state as it is once the prepared sends that
    /// expired or were freed are dropped. A panic in `work` is returned as an error and
    /// leaves the wallet usable.
    fn read_sends<T>(
        &self,
        work: impl FnOnce(&WalletState) -> Result<T, OnchainWalletError>,
    ) -> Result<T, OnchainWalletError> {
        self.with_state(|state| {
            self.purge_expired(state);
            let state = &*state;
            catch_panic(|| work(state), OnchainWalletError::internal)
        })
    }

    /// The prepared sends whose objects the app let go of. Freeing an object must not wait
    /// for the state lock, which a slow call can hold, so the id is left here and the next
    /// call that looks at held coins forgets the send.
    fn freed_sends(&self) -> std::sync::MutexGuard<'_, Vec<u64>> {
        // A list of ids, pushed and taken whole: a panic cannot leave it half written.
        lock_or_recover(&self.freed_sends, "onchain wallet freed sends")
    }

    /// Forgets a prepared send: its coins are free, and its change address goes to the
    /// next send, since no wallet heard of it.
    fn discard_prepared(state: &mut WalletState, id: u64) {
        state.sends.prepared.remove(&id);
        state.sends.release(id);
    }

    /// The coins a send may spend, which are the ones the spendable balance counts:
    /// confirmed and mature, plus unconfirmed ones of transactions only this wallet could
    /// have made, plus other unconfirmed coins when the wallet was opened to count them.
    /// Coins a built transaction holds are left out.
    fn spendable_coins(&self, state: &WalletState) -> Vec<(OnchainWalletAccount, LocalOutput)> {
        self.spendable_classed(state)
            .into_iter()
            .map(|(account, output, _)| (account, output))
            .collect()
    }

    /// [`Self::spendable_coins`], each with what kind of coin it is.
    fn spendable_classed(
        &self,
        state: &WalletState,
    ) -> Vec<(OnchainWalletAccount, LocalOutput, CoinClass)> {
        let counted = Counted::new(&state.aggregate);
        let mut coins = Vec::new();
        for account in state.loaded_accounts() {
            let Some(wallet) = state.aggregate.wallet(&account) else {
                continue;
            };
            let tip_height = wallet.latest_checkpoint().height();
            for output in wallet.list_unspent() {
                if output.is_spent || Self::is_held(state, &output.outpoint) {
                    continue;
                }
                let class = counted.classify(tip_height, &output);
                let spendable = match class {
                    CoinClass::Confirmed | CoinClass::TrustedPending => true,
                    CoinClass::UntrustedPending => self.include_untrusted_pending_in_spendable,
                    CoinClass::Immature => false,
                };
                if spendable {
                    coins.push((account, output, class));
                }
            }
        }
        coins
    }

    fn utxo(&self, account: OnchainWalletAccount, output: &LocalOutput) -> OnchainWalletUtxo {
        let confirmation_height = match &output.chain_position {
            ChainPosition::Confirmed { anchor, .. } => Some(anchor.block_id.height),
            ChainPosition::Unconfirmed { .. } => None,
        };
        OnchainWalletUtxo {
            txid: output.outpoint.txid.to_string(),
            vout: output.outpoint.vout,
            value_sats: output.txout.value.to_sat(),
            address: Address::from_script(&output.txout.script_pubkey, self.network)
                .ok()
                .map(|address| address.to_string()),
            account,
            keychain: output.keychain.into(),
            derivation_index: output.derivation_index,
            is_confirmed: confirmation_height.is_some(),
            confirmation_height,
        }
    }

    fn parse_address(&self, address: &str) -> Result<ScriptBuf, OnchainWalletError> {
        let unchecked: Address<bitcoin::address::NetworkUnchecked> = address
            .trim()
            .parse()
            .map_err(|_| OnchainWalletError::InvalidAddress)?;
        unchecked
            .require_network(self.network)
            .map(|address| address.script_pubkey())
            .map_err(|_| OnchainWalletError::AddressNetworkMismatch)
    }

    fn check_amount(recipient: &ScriptBuf, amount_sats: u64) -> Result<(), OnchainWalletError> {
        if amount_sats == 0 {
            return Err(OnchainWalletError::ZeroAmount);
        }
        let min_sats = recipient.minimal_non_dust().to_sat();
        if amount_sats < min_sats {
            return Err(OnchainWalletError::AmountBelowDust { min_sats });
        }
        if amount_sats > Amount::MAX_MONEY.to_sat() {
            return Err(OnchainWalletError::InsufficientFunds);
        }
        Ok(())
    }

    // ── Building ────────────────────────────────────────────────────────

    /// The most the signature of an output on `keychain` of `account` weighs.
    fn satisfaction_wu(
        state: &WalletState,
        account: OnchainWalletAccount,
        keychain: KeychainKind,
        script: &ScriptBuf,
    ) -> u64 {
        state
            .aggregate
            .wallet(&account)
            .and_then(|wallet| {
                wallet
                    .public_descriptor(keychain)
                    .max_weight_to_satisfy()
                    .ok()
            })
            .unwrap_or_else(|| bdk_wallet_aggregate::utxo::calculate_utxo_weight(script))
            .to_wu()
    }

    fn coin(state: &WalletState, account: OnchainWalletAccount, output: &LocalOutput) -> Coin {
        Coin {
            outpoint: output.outpoint,
            txout: output.txout.clone(),
            satisfaction_wu: Self::satisfaction_wu(
                state,
                account,
                output.keychain,
                &output.txout.script_pubkey,
            ),
        }
    }

    /// The coin at `outpoint`, spent or not, when one of the accounts owns it.
    fn coin_at(state: &WalletState, outpoint: OutPoint) -> Option<Coin> {
        let txout = known_txout(&state.aggregate, outpoint)?;
        let (account, keychain) =
            state
                .aggregate
                .wallets()
                .iter()
                .find_map(|(account, wallet)| {
                    wallet
                        .derivation_of_spk(txout.script_pubkey.clone())
                        .map(|(keychain, _)| (*account, keychain))
                })?;
        let satisfaction_wu = Self::satisfaction_wu(state, account, keychain, &txout.script_pubkey);
        Some(Coin {
            outpoint,
            txout,
            satisfaction_wu,
        })
    }

    /// The change address of the next transaction: the lowest index of the primary
    /// account's change keychain that no transaction pays which is confirmed, pending, held
    /// or handed to a server with no settled outcome. A send that was refused or cancelled
    /// took no index, so any number of them leaves no gap a restore from the seed would
    /// stop at. An index a transaction that may be in the network pays is never given again.
    fn next_change(&self, state: &WalletState) -> (ScriptBuf, OnchainWalletAccount, u32) {
        let account = state.primary_account();
        let wallet = state.aggregate.primary_wallet();
        let mut used: HashSet<u32> = wallet
            .list_output()
            .filter(|output| output.keychain == KeychainKind::Internal)
            .map(|output| output.derivation_index)
            .collect();
        let mut pays = |tx: &Transaction| {
            for output in &tx.output {
                if let Some((KeychainKind::Internal, index)) =
                    wallet.derivation_of_spk(output.script_pubkey.clone())
                {
                    used.insert(index);
                }
            }
        };
        for row in state.sends.broadcasts.values() {
            pays(&row.tx);
        }
        for prepared in state.sends.prepared.values() {
            pays(&prepared.tx);
        }
        // One that is tracked no more, and can still confirm.
        for retired in state.sends.retired.values() {
            pays(&retired.row.tx);
        }
        // A held transaction's index can be past what the wallet has derived so far.
        used.extend(
            state
                .sends
                .prepared
                .values()
                .filter_map(|prepared| prepared.change)
                .filter(|(holder, _)| *holder == account)
                .map(|(_, index)| index),
        );
        let index = (0..=MAX_DERIVATION_INDEX)
            .find(|index| !used.contains(index))
            .unwrap_or(0);
        let script = wallet
            .peek_address(KeychainKind::Internal, index)
            .address
            .script_pubkey();
        (script, account, index)
    }

    /// The coins among the spendable ones that `chosen` names, in its order.
    fn chosen_coins(
        state: &WalletState,
        spendable: &[(OnchainWalletAccount, LocalOutput)],
        chosen: &[OutPoint],
    ) -> Result<Vec<Coin>, OnchainWalletError> {
        if chosen.is_empty() {
            return Err(OnchainWalletError::invalid_input(
                "no output is chosen to spend",
            ));
        }
        let by_outpoint: HashMap<OutPoint, &(OnchainWalletAccount, LocalOutput)> = spendable
            .iter()
            .map(|entry| (entry.1.outpoint, entry))
            .collect();
        chosen
            .iter()
            .map(|outpoint| {
                by_outpoint
                    .get(outpoint)
                    .map(|(account, output)| Self::coin(state, *account, output))
                    .ok_or(OnchainWalletError::UtxoNotSpendable)
            })
            .collect()
    }

    /// The coins a new payment to `scripts` must spend: one of every stored transaction of
    /// the payments there whose outcome is not settled
    /// ([`SendBook::unsettled_payments_to`]), so that only one of them all can confirm.
    /// With `chosen` coins, checks that they have one of each. Fails with the txid of a
    /// transaction of the payment when no coin of one can be spent, which the app answers
    /// by syncing, or by sending that one again, replacing it or dismissing it.
    fn coins_of_unsettled_payments(
        state: &WalletState,
        spendable: &[(OnchainWalletAccount, LocalOutput)],
        scripts: &[ScriptBuf],
        chosen: Option<&[OutPoint]>,
    ) -> Result<(Vec<OutPoint>, Vec<Txid>), OnchainWalletError> {
        let scripts: Vec<ScriptBuf> = scripts
            .iter()
            .filter(|script| !is_ours(&state.aggregate, script))
            .cloned()
            .collect();
        let unsettled = state.sends.unsettled_payments_to(&scripts);
        let mut forced: Vec<OutPoint> = Vec::new();
        for (version, tracked) in &unsettled.versions {
            let inputs: Vec<OutPoint> = version
                .tx
                .input
                .iter()
                .map(|input| input.previous_output)
                .collect();
            let refused = || state.sends.refusal(version, *tracked, &unsettled.payments);
            match chosen {
                Some(chosen) => {
                    if !inputs.iter().any(|outpoint| chosen.contains(outpoint)) {
                        return Err(refused());
                    }
                }
                None => {
                    if inputs.iter().any(|outpoint| forced.contains(outpoint)) {
                        continue;
                    }
                    let coin = spendable
                        .iter()
                        .map(|(_, output)| output)
                        .filter(|output| inputs.contains(&output.outpoint))
                        .max_by_key(|output| (output.txout.value, output.outpoint))
                        .ok_or_else(refused)?;
                    forced.push(coin.outpoint);
                }
            }
        }
        Ok((forced, unsettled.payments))
    }

    /// `tx` of the coin at `txid` and the unconfirmed transactions before it, for what a
    /// payment from the coin waits behind. One whose fee the wallet cannot tell stands
    /// alone and pays nothing.
    fn waits_behind(state: &WalletState, txid: Txid) -> Vec<Ancestor> {
        let Some(tx) = any_tx(&state.aggregate, txid) else {
            return Vec::new();
        };
        match transaction_fee(&state.aggregate, &tx) {
            Some(fee) => Self::ancestors(state, &tx, fee),
            None => vec![Ancestor {
                txid,
                fee: 0,
                weight: tx.weight().to_wu(),
                parents: Vec::new(),
            }],
        }
    }

    /// What it would cost to bring the unconfirmed transactions before `inputs` to `rate`:
    /// nothing when a miner takes them at that rate as they are. The payment does not pay
    /// this. It is what a payment from these coins is behind one from confirmed coins.
    fn lift_cost(behind: &HashMap<Txid, Vec<Ancestor>>, inputs: &[Coin], rate: FeeRate) -> u64 {
        let mut seen: HashSet<Txid> = HashSet::new();
        let mut before: Vec<Ancestor> = Vec::new();
        for coin in inputs {
            for ancestor in behind.get(&coin.outpoint.txid).into_iter().flatten() {
                if seen.insert(ancestor.txid) {
                    before.push(ancestor.clone());
                }
            }
        }
        if before.is_empty() {
            return 0;
        }
        let (fee, weight) = left_to_lift(&before, rate.to_sat_per_kwu());
        build::fee_at(rate, weight).saturating_sub(fee)
    }

    /// The fee the transactions a node may hold on `inputs` ask a replacement to pay at
    /// least, for the check of the signed transaction. `ReplacementFeeTooLow` with the rate
    /// that would do when `plan`, laid out at `rate`, pays less than they ask.
    fn fee_to_beat(
        rivals: &Rivals,
        view: &Counted<'_>,
        inputs: &[Coin],
        rate: FeeRate,
        plan: &Plan,
    ) -> Result<Option<u64>, OnchainWalletError> {
        let outpoints = || inputs.iter().map(|coin| coin.outpoint);
        let beside = standing_on(view, inputs);
        if let Some(min_sat_per_kwu) = rivals.short_of(
            outpoints(),
            &beside,
            rate.to_sat_per_kwu(),
            plan.fee,
            plan.weight,
        ) {
            return Err(OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu });
        }
        Ok(rivals.floor(outpoints(), &beside).map(|floor| floor.fee))
    }

    /// Splits `contested`, coins that transactions this wallet handed out also spend, into
    /// those worth spending beside `base` at `rate` and those that are not.
    ///
    /// A coin with a rival on it costs more than its own input: the whole transaction
    /// has to pay the rival's fee and beat its rate. Coins that a rival connects are
    /// judged together, the groups that ask for the lowest rate first, and a group is
    /// taken when the transaction delivers more with it, at the rate it then needs, than
    /// without it. A small coin under an expensive transaction is left where it is, as a
    /// coin is that holds less than its own input costs.
    ///
    /// What a set delivers is measured as one output to `script`.
    fn worth_their_rivals(
        rivals: &Rivals,
        view: &Counted<'_>,
        base: Vec<Coin>,
        contested: Vec<Coin>,
        script: &ScriptBuf,
        rate: FeeRate,
    ) -> (Vec<Coin>, Vec<Coin>) {
        if contested.is_empty() {
            return (base, contested);
        }
        let output = [TxOut {
            value: Amount::ZERO,
            script_pubkey: script.clone(),
        }];
        let dust = script.minimal_non_dust().to_sat();
        // The rate a transaction of `set` needs, `rate` or more, and what it delivers.
        let judged = |set: &[Coin]| -> (u64, u64) {
            let asked = rate.to_sat_per_kwu();
            if set.is_empty() {
                return (asked, 0);
            }
            let weight = build::signed_weight(set, &output);
            let needed = rivals
                .short_of(
                    set.iter().map(|coin| coin.outpoint),
                    &standing_on(view, set),
                    asked,
                    build::fee_at(rate, weight),
                    weight,
                )
                .unwrap_or(asked);
            if needed > MAX_FEE_RATE_SAT_PER_KWU {
                return (needed, 0);
            }
            let fee = build::fee_at(FeeRate::from_sat_per_kwu(needed), weight);
            let held = set.iter().map(Coin::value).fold(0, u64::saturating_add);
            let delivered = held.saturating_sub(fee);
            (needed, if delivered < dust { 0 } else { delivered })
        };
        let mut by_outpoint: HashMap<OutPoint, Coin> = contested
            .into_iter()
            .map(|coin| (coin.outpoint, coin))
            .collect();
        let mut groups: Vec<Vec<Coin>> = rivals
            .groups(by_outpoint.keys().copied().collect::<Vec<_>>().into_iter())
            .into_iter()
            .map(|group| {
                group
                    .iter()
                    .filter_map(|outpoint| by_outpoint.remove(outpoint))
                    .collect()
            })
            .collect();
        groups.sort_by_cached_key(|group: &Vec<Coin>| {
            (judged(group).0, group.first().map(|coin| coin.outpoint))
        });
        let mut inputs = base;
        let mut left: Vec<Coin> = Vec::new();
        let mut delivered = judged(&inputs).1;
        for group in groups {
            let before = inputs.len();
            inputs.extend(group);
            let with = judged(&inputs).1;
            if with > delivered {
                delivered = with;
            } else {
                left.extend(inputs.drain(before..));
            }
        }
        // No rival spends these, whatever the caller took them for.
        inputs.extend(by_outpoint.into_values());
        (inputs, left)
    }

    /// Whether `inputs` hold enough for what the rivals on them ask: laid out by `layout`
    /// at the rate the rivals need, the transaction still comes out. `first` is the
    /// layout at `rate`. A set that pays at the rate asked for and cannot pay at the
    /// rate its rivals ask is short of funds, not of a rate, and needs another coin.
    fn funds_reach(
        rivals: &Rivals,
        view: &Counted<'_>,
        inputs: &[Coin],
        rate: FeeRate,
        first: &Plan,
        layout: &dyn Fn(FeeRate) -> Result<Plan, Short>,
    ) -> bool {
        if !inputs.iter().any(|coin| rivals.spends(&coin.outpoint)) {
            return true;
        }
        let beside = standing_on(view, inputs);
        let mut at = rate.to_sat_per_kwu();
        let mut plan = first.clone();
        // The layout can change with the rate, change giving way to none: asked again a
        // few times, as the caller's caller does.
        for _ in 0..4 {
            let asked = rivals.short_of(
                inputs.iter().map(|coin| coin.outpoint),
                &beside,
                at,
                plan.fee,
                plan.weight,
            );
            match asked {
                None => return true,
                Some(min) if min > MAX_FEE_RATE_SAT_PER_KWU => return false,
                Some(min) => match layout(FeeRate::from_sat_per_kwu(min)) {
                    Ok(next) => {
                        at = min;
                        plan = next;
                    }
                    Err(Short) => return false,
                },
            }
        }
        false
    }

    /// Puts `contested`, coins that transactions this wallet handed out also spend, in the
    /// order a transaction that already spends `fixed` takes them: each time the coin
    /// that adds least to what a node asks for the replacement, then the one that
    /// brings most after its own fee. A small coin under a cheap transaction comes
    /// before a large one under an expensive one.
    fn cheapest_rivals_first(
        rivals: &Rivals,
        fixed: &[OutPoint],
        mut contested: Vec<Coin>,
        rate: FeeRate,
    ) -> Vec<Coin> {
        /// With more coins than this they are taken by what they bring.
        const MAX_RANKED: usize = 24;
        contested
            .sort_by_key(|coin| (std::cmp::Reverse(coin.effective_value(rate)), coin.outpoint));
        if contested.len() > MAX_RANKED {
            return contested;
        }
        let beside = Beside::default();
        let mut taken: Vec<OutPoint> = fixed.to_vec();
        let mut ordered = Vec::with_capacity(contested.len());
        while !contested.is_empty() {
            let asked = |coin: &Coin| {
                let with = taken.iter().copied().chain(std::iter::once(coin.outpoint));
                rivals
                    .floor(with, &beside)
                    .map_or((0, 0), |floor| (floor.fee, floor.top_sat_per_kvb))
            };
            let next = contested
                .iter()
                .enumerate()
                .min_by_key(|(position, coin)| (asked(coin), *position))
                .map_or(0, |(position, _)| position);
            let coin = contested.remove(next);
            taken.push(coin.outpoint);
            ordered.push(coin);
        }
        ordered
    }

    /// [`Self::draft_payment_at`] at the rate asked for, or `ReplacementFeeTooLow` with the
    /// lowest rate it can be made at.
    fn draft_payment(
        &self,
        state: &WalletState,
        recipient: &ScriptBuf,
        amount_sats: u64,
        rate: FeeRate,
        chosen: Option<&[OutPoint]>,
    ) -> Result<Draft, OnchainWalletError> {
        at_asked_rate(rate, |rate| {
            self.draft_payment_at(state, recipient, amount_sats, rate, chosen)
        })
    }

    /// Lays out a payment of `amount_sats` to `recipient`: from the chosen coins exactly
    /// when given, else from the coins worth spending that make it cheapest.
    ///
    /// The coins are offered in steps, and the first step that pays is taken:
    ///
    /// 1. Confirmed coins, and the wallet's own unconfirmed change when the unconfirmed
    ///    transactions before it already pay the rate asked for: a miner takes those as
    ///    soon as it would take the payment. Change of a transaction whose broadcast has
    ///    no known outcome, or that the last sync missed, is left for step 2.
    /// 2. The rest of the wallet's own unconfirmed change with them. This is compared with
    ///    step 1 when both pay: the fee of each, plus what it would cost to bring the
    ///    transactions before the change to the rate, and the cheaper is taken.
    /// 3. Unconfirmed coins of others, when the wallet spends those at all.
    /// 4. Coins that a transaction this wallet handed out earlier also spends, one a sync
    ///    dropped or the app dismissed. A node that kept that one asks the payment to
    ///    replace it, so these come last, and with confirmed coins only beside them:
    ///    nodes do not let a replacement add an unconfirmed coin. An unconfirmed coin
    ///    that the earlier transaction spent is none it adds, and is taken while every
    ///    earlier transaction on the payment's coins spent from the same transaction:
    ///    a node can hold any one of them without the others.
    ///
    /// A payment to an address of an unsettled payment has to spend a coin of it, and
    /// adds coins as in step 4.
    ///
    /// In a step two sets are laid out and the one with the lower fee is taken: the coins
    /// that bring most after their own fee, as few as pay the amount, and the set Branch
    /// and Bound finds that pays it with nothing left for change, when there is one.
    /// Nothing is drawn at random, so the same wallet and request give the same coins and
    /// fee, in a quote and in a send.
    ///
    /// The fee is what `rate` gives. When the coins have a transaction on them that asks
    /// for more, the answer is `ReplacementFeeTooLow` with the rate that would do.
    fn draft_payment_at(
        &self,
        state: &WalletState,
        recipient: &ScriptBuf,
        amount_sats: u64,
        rate: FeeRate,
        chosen: Option<&[OutPoint]>,
    ) -> Result<Draft, OnchainWalletError> {
        struct Offer {
            class: CoinClass,
            /// A transaction this wallet handed out spends it.
            contested: bool,
            /// Unconfirmed change with transactions before it that pay less than the rate.
            waits: bool,
            candidate: Candidate,
        }
        let classed = self.spendable_classed(state);
        let spendable: Vec<(OnchainWalletAccount, LocalOutput)> = classed
            .iter()
            .map(|(account, output, _)| (*account, output.clone()))
            .collect();
        let payments = vec![TxOut {
            value: Amount::from_sat(amount_sats),
            script_pubkey: recipient.clone(),
        }];
        let (change_script, account, index) = self.next_change(state);
        let view = Counted::new(&state.aggregate);
        let rivals = rivals(state, &view, None);
        // Where the change sits says nothing about which output it is.
        let change_at = self.change_place(2);
        let layout = |inputs: &[Coin]| {
            build::plan(
                inputs,
                &payments,
                Remainder::Change(&change_script),
                change_at,
                rate,
            )
        };

        let (must_spend, _) = Self::coins_of_unsettled_payments(
            state,
            &spendable,
            std::slice::from_ref(recipient),
            chosen,
        )?;
        let (inputs, plan) = match chosen {
            Some(chosen) => {
                let inputs = Self::chosen_coins(state, &spendable, chosen)?;
                Chain::new(&view).take_all(&inputs)?;
                let plan = layout(&inputs).map_err(|_| OnchainWalletError::InsufficientFunds)?;
                (inputs, plan)
            }
            None => {
                // A coin of an unsettled payment to the recipient goes in whatever it costs.
                let forced: Vec<Coin> = spendable
                    .iter()
                    .filter(|(_, output)| must_spend.contains(&output.outpoint))
                    .map(|(account, output)| Self::coin(state, *account, output))
                    .collect();
                Chain::new(&view).take_all(&forced)?;
                let mut behind: HashMap<Txid, Vec<Ancestor>> = HashMap::new();
                let mut offers: Vec<Offer> = Vec::new();
                for (account, output, class) in &classed {
                    if must_spend.contains(&output.outpoint) {
                        continue;
                    }
                    let coin = Self::coin(state, *account, output);
                    if !coin.is_economical(rate) {
                        continue;
                    }
                    let waits = *class == CoinClass::TrustedPending && {
                        let txid = coin.outpoint.txid;
                        let before = behind
                            .entry(txid)
                            .or_insert_with(|| Self::waits_behind(state, txid));
                        // A transaction of this wallet that no server is known to have,
                        // or that the last sync missed, is not one to build on first.
                        let unsure =
                            state.sends.missed.contains_key(&txid)
                                || state.sends.broadcasts.get(&txid).is_some_and(|row| {
                                    row.state != OnchainBroadcastState::Accepted
                                });
                        unsure || left_to_lift(before, rate.to_sat_per_kwu()).1 > 0
                    };
                    offers.push(Offer {
                        class: *class,
                        contested: rivals.spends(&coin.outpoint),
                        waits,
                        candidate: Candidate {
                            coin,
                            output: output.clone(),
                        },
                    });
                }
                // In one order whatever order the wallets list them in.
                offers.sort_by_key(|offer| offer.candidate.coin.outpoint);

                // One that nodes relay before one they do not, then the lower fee with
                // what the coins wait behind, then the fewer inputs.
                let cost = |(inputs, plan): &(Vec<Coin>, Plan)| {
                    (
                        plan.weight > MAX_STANDARD_TX_WEIGHT,
                        plan.fee
                            .saturating_add(Self::lift_cost(&behind, inputs, rate)),
                        inputs.len(),
                    )
                };
                let confirmed = |offer: &Offer| offer.class == CoinClass::Confirmed;
                // Of the coins a transaction of this wallet also spends, those that bring
                // more than that transaction makes the payment pay, and the place of
                // each among them: the ones that cost least to take first.
                let mut not_worth: HashSet<OutPoint> = HashSet::new();
                let mut place: HashMap<OutPoint, usize> = HashMap::new();
                if offers.iter().any(|offer| offer.contested) {
                    let (base, contested): (Vec<&Offer>, Vec<&Offer>) = offers
                        .iter()
                        .filter(|offer| confirmed(offer) || offer.contested)
                        .partition(|offer| !offer.contested);
                    let coins = |offers: &[&Offer]| -> Vec<Coin> {
                        offers
                            .iter()
                            .map(|offer| offer.candidate.coin.clone())
                            .collect()
                    };
                    let mut beside = forced.clone();
                    beside.extend(coins(&base));
                    let (worth, left) = Self::worth_their_rivals(
                        &rivals,
                        &view,
                        beside,
                        coins(&contested),
                        recipient,
                        rate,
                    );
                    not_worth.extend(left.iter().map(|coin| coin.outpoint));
                    let fixed: Vec<OutPoint> = forced.iter().map(|coin| coin.outpoint).collect();
                    let worth: Vec<Coin> = worth
                        .into_iter()
                        .filter(|coin| {
                            rivals.spends(&coin.outpoint) && !fixed.contains(&coin.outpoint)
                        })
                        .collect();
                    place.extend(
                        Self::cheapest_rivals_first(&rivals, &fixed, worth, rate)
                            .iter()
                            .enumerate()
                            .map(|(position, coin)| (coin.outpoint, position)),
                    );
                }
                // The best set among `pool`, or whether coins that would have covered the
                // amount were passed over for the unconfirmed chain before them.
                let pay_from = |pool: Vec<&Offer>| -> Result<(Vec<Coin>, Plan), bool> {
                    if Chain::new(&view).take_all(&forced).is_err() {
                        return Err(true);
                    }
                    // The coins of `among` that bring most after their own fee, as few
                    // as pay the amount, with what they hold and what the coins passed
                    // over for the chain before them hold.
                    let most_first = |among: &[&Offer]| -> (Option<(Vec<Coin>, Plan)>, u64, u64) {
                        let mut order = among.to_vec();
                        order.sort_by_key(|offer| {
                            let coin = &offer.candidate.coin;
                            (
                                offer.contested,
                                place.get(&coin.outpoint).copied().unwrap_or(0),
                                std::cmp::Reverse(coin.effective_value(rate)),
                                coin.outpoint,
                            )
                        });
                        let mut order = order.into_iter();
                        let mut chain = Chain::new(&view);
                        if chain.take_all(&forced).is_err() {
                            return (None, 0, 0);
                        }
                        let mut inputs = forced.clone();
                        let mut value = inputs.iter().map(Coin::value).fold(0, u64::saturating_add);
                        let mut passed_over = 0u64;
                        // The transactions whose unconfirmed outputs were taken from the pool,
                        // kept when the set can have a rival on it.
                        let replaces =
                            !forced.is_empty() || among.iter().any(|offer| offer.contested);
                        let mut unconfirmed_parents: Vec<Txid> = Vec::new();
                        // The first set that pays the amount, kept in case no larger one
                        // pays what the rivals on its coins ask either.
                        let mut short_of_rivals: Option<(Vec<Coin>, Plan)> = None;
                        let found = loop {
                            // No layout pays more than its inputs hold.
                            if value >= amount_sats {
                                if let Ok(plan) = layout(&inputs) {
                                    let reach = Self::funds_reach(
                                        &rivals,
                                        &view,
                                        &inputs,
                                        rate,
                                        &plan,
                                        &|rate| {
                                            build::plan(
                                                &inputs,
                                                &payments,
                                                Remainder::Change(&change_script),
                                                change_at,
                                                rate,
                                            )
                                        },
                                    );
                                    if reach {
                                        break Some((inputs, plan));
                                    }
                                    if short_of_rivals.is_none() {
                                        short_of_rivals = Some((inputs.clone(), plan));
                                    }
                                }
                            }
                            match order.next() {
                                Some(offer) => {
                                    let coin = &offer.candidate.coin;
                                    // A replacement must not add an unconfirmed coin: with
                                    // this coin, every rival on the set has to have spent
                                    // from the parents of its unconfirmed ones.
                                    let checked =
                                        replaces && (offer.contested || !confirmed(offer));
                                    let mut parents = Vec::new();
                                    if checked {
                                        parents.clone_from(&unconfirmed_parents);
                                        if !confirmed(offer) {
                                            parents.push(coin.outpoint.txid);
                                        }
                                    }
                                    let adds_none = parents.is_empty()
                                        || rivals.all_spend_from(
                                            inputs
                                                .iter()
                                                .map(|taken| taken.outpoint)
                                                .chain(std::iter::once(coin.outpoint)),
                                            &parents,
                                        );
                                    if !adds_none {
                                        continue;
                                    }
                                    if chain.take(coin.outpoint.txid) {
                                        value = value.saturating_add(coin.value());
                                        inputs.push(coin.clone());
                                        if checked {
                                            unconfirmed_parents = parents;
                                        }
                                    } else {
                                        passed_over = passed_over.saturating_add(coin.value());
                                    }
                                }
                                None => break short_of_rivals.take(),
                            }
                        };
                        (found, value, passed_over)
                    };
                    let (mut by_value, value, passed_over) = most_first(&pool);
                    // With a rival on the coins the fee is what the rival asks, when
                    // that is more than the rate gives.
                    let replaces = !forced.is_empty() || pool.iter().any(|offer| offer.contested);
                    let cost = |set: &(Vec<Coin>, Plan)| {
                        let (nonstandard, mut fee, count) = cost(set);
                        if replaces {
                            let (inputs, plan) = set;
                            let asked = rivals.short_of(
                                inputs.iter().map(|coin| coin.outpoint),
                                &standing_on(&view, inputs),
                                rate.to_sat_per_kwu(),
                                plan.fee,
                                plan.weight,
                            );
                            if let Some(min) = asked {
                                let at = FeeRate::from_sat_per_kwu(min);
                                fee = fee.max(build::fee_at(at, plan.weight));
                            }
                        }
                        (nonstandard, fee, count)
                    };
                    // The coin that brings most is not the cheapest to spend when the
                    // coins are of several address types: a legacy input costs more
                    // than twice a taproot one. The coins of each type alone are laid
                    // out too, and the cheapest layout is taken.
                    let mut kinds: Vec<u64> = pool
                        .iter()
                        .map(|offer| offer.candidate.coin.weight())
                        .collect();
                    kinds.sort_unstable();
                    kinds.dedup();
                    if kinds.len() > 1 {
                        for kind in kinds {
                            let alike: Vec<&Offer> = pool
                                .iter()
                                .copied()
                                .filter(|offer| offer.candidate.coin.weight() == kind)
                                .collect();
                            if let (Some(set), _, _) = most_first(&alike) {
                                if by_value.as_ref().is_none_or(|best| cost(&set) < cost(best)) {
                                    by_value = Some(set);
                                }
                            }
                        }
                    }
                    // A forced coin is not one Branch and Bound may leave out, and it is
                    // not offered a coin that would make the payment a replacement.
                    let free: Vec<Candidate> = pool
                        .iter()
                        .filter(|offer| !offer.contested)
                        .map(|offer| offer.candidate.clone())
                        .collect();
                    let matched = forced
                        .is_empty()
                        .then(|| {
                            select::exact_match(&free, amount_sats, recipient, &change_script, rate)
                        })
                        .flatten()
                        .and_then(|picked| {
                            let picked: HashSet<OutPoint> = picked.into_iter().collect();
                            let inputs: Vec<Coin> = free
                                .iter()
                                .filter(|candidate| picked.contains(&candidate.coin.outpoint))
                                .map(|candidate| candidate.coin.clone())
                                .collect();
                            Chain::new(&view).take_all(&inputs).ok()?;
                            layout(&inputs).ok().map(|plan| (inputs, plan))
                        });
                    let found = match (by_value, matched) {
                        (Some(by_value), Some(matched)) if cost(&matched) < cost(&by_value) => {
                            Some(matched)
                        }
                        (Some(by_value), _) => Some(by_value),
                        (None, matched) => matched,
                    };
                    found.ok_or(passed_over > 0 && value.saturating_add(passed_over) >= amount_sats)
                };
                let own =
                    |offer: &Offer| confirmed(offer) || offer.class == CoinClass::TrustedPending;
                let pool = |keep: &dyn Fn(&Offer) -> bool| -> Vec<&Offer> {
                    offers.iter().filter(|offer| keep(offer)).collect()
                };
                let mut chain_full = false;
                let mut found: Option<(Vec<Coin>, Plan)> = None;
                if forced.is_empty() {
                    match pay_from(pool(&|offer| {
                        !offer.contested && own(offer) && !offer.waits
                    })) {
                        Ok(set) => found = Some(set),
                        Err(by_chain) => chain_full |= by_chain,
                    }
                    if offers.iter().any(|offer| !offer.contested && offer.waits) {
                        match pay_from(pool(&|offer| !offer.contested && own(offer))) {
                            Ok(set) => {
                                if found.as_ref().is_none_or(|first| cost(&set) < cost(first)) {
                                    found = Some(set);
                                }
                            }
                            Err(by_chain) => chain_full |= by_chain,
                        }
                    }
                    if found.is_none() && offers.iter().any(|offer| !offer.contested && !own(offer))
                    {
                        match pay_from(pool(&|offer| !offer.contested)) {
                            Ok(set) => found = Some(set),
                            Err(by_chain) => chain_full |= by_chain,
                        }
                    }
                }
                if found.is_none()
                    && (!forced.is_empty() || offers.iter().any(|offer| offer.contested))
                {
                    match pay_from(pool(&|offer| {
                        (confirmed(offer) || offer.contested)
                            && !not_worth.contains(&offer.candidate.coin.outpoint)
                    })) {
                        Ok(set) => found = Some(set),
                        Err(by_chain) => chain_full |= by_chain,
                    }
                }
                match found {
                    Some(found) => found,
                    None if chain_full => {
                        return Err(OnchainWalletError::TooManyUnconfirmedAncestors)
                    }
                    None => return Err(OnchainWalletError::InsufficientFunds),
                }
            }
        };
        let replaced_fee = Self::fee_to_beat(&rivals, &view, &inputs, rate, &plan)?;
        let held = inputs.iter().map(|coin| coin.outpoint).collect();
        let change = plan.remainder.map(|_| (account, index));
        Ok(Draft {
            inputs,
            payments,
            plan,
            remainder: change_script,
            remainder_required: false,
            remainder_ours: true,
            rate,
            kind: OnchainBroadcastKind::Send,
            replaces: None,
            replaced_fee,
            held,
            change,
            left_out: LeftOut::default(),
        })
    }

    /// [`Self::draft_drain_at`] at the rate asked for, or `ReplacementFeeTooLow` with the
    /// lowest rate it can be made at.
    fn draft_drain(
        &self,
        state: &WalletState,
        destination: &ScriptBuf,
        rate: FeeRate,
        chosen: Option<&[OutPoint]>,
    ) -> Result<Draft, OnchainWalletError> {
        at_asked_rate(rate, |rate| {
            self.draft_drain_at(state, destination, rate, chosen)
        })
    }

    /// Lays out a send of everything to `destination`: every spendable coin, or the chosen
    /// ones, that brings more than its own fee at `rate`. The others are left where they
    /// are and counted in the draft. A send to an address of an unsettled payment replaces
    /// that payment, and takes confirmed coins only beside the coin of it.
    fn draft_drain_at(
        &self,
        state: &WalletState,
        destination: &ScriptBuf,
        rate: FeeRate,
        chosen: Option<&[OutPoint]>,
    ) -> Result<Draft, OnchainWalletError> {
        let classed = self.spendable_classed(state);
        let unconfirmed: HashSet<OutPoint> = classed
            .iter()
            .filter(|(_, _, class)| *class != CoinClass::Confirmed)
            .map(|(_, output, _)| output.outpoint)
            .collect();
        let spendable: Vec<(OnchainWalletAccount, LocalOutput)> = classed
            .into_iter()
            .map(|(account, output, _)| (account, output))
            .collect();
        let mut coins: Vec<Coin> = match chosen {
            Some(chosen) => Self::chosen_coins(state, &spendable, chosen)?,
            None => spendable
                .iter()
                .map(|(account, output)| Self::coin(state, *account, output))
                .collect(),
        };
        if coins.is_empty() {
            return Err(OnchainWalletError::NoSpendableOutputs);
        }
        coins.sort_by_key(|coin| coin.outpoint);
        let (must_spend, _) = Self::coins_of_unsettled_payments(
            state,
            &spendable,
            std::slice::from_ref(destination),
            chosen,
        )?;
        let view = Counted::new(&state.aggregate);
        let mut chain = Chain::new(&view);
        // A coin of an unsettled payment to the destination goes in whatever it costs.
        let (forced, others): (Vec<Coin>, Vec<Coin>) = coins
            .into_iter()
            .partition(|coin| must_spend.contains(&coin.outpoint));
        chain.take_all(&forced)?;
        // Nodes do not let a replacement add unconfirmed coins.
        let confirmed_only = !forced.is_empty() && chosen.is_none();
        let mut inputs = forced;
        let mut left: Vec<Coin> = Vec::new();
        let mut behind_a_full_chain = false;
        for coin in others {
            if !coin.is_economical(rate) || (confirmed_only && unconfirmed.contains(&coin.outpoint))
            {
                left.push(coin);
            } else if chain.take(coin.outpoint.txid) {
                inputs.push(coin);
            } else if chosen.is_some() {
                return Err(OnchainWalletError::TooManyUnconfirmedAncestors);
            } else {
                // Too many unconfirmed transactions come before it: nodes would not relay
                // a transaction that spends it with the others.
                behind_a_full_chain = true;
                left.push(coin);
            }
        }
        if inputs.is_empty() && behind_a_full_chain {
            return Err(OnchainWalletError::TooManyUnconfirmedAncestors);
        }
        // A coin under a transaction this wallet handed out earlier is worth spending
        // when it brings more than that transaction makes this one pay. One the send has
        // to spend is not asked.
        let rivals = rivals(state, &view, None);
        let (base, contested): (Vec<Coin>, Vec<Coin>) = inputs.into_iter().partition(|coin| {
            must_spend.contains(&coin.outpoint) || !rivals.spends(&coin.outpoint)
        });
        let (mut inputs, not_worth) =
            Self::worth_their_rivals(&rivals, &view, base, contested, destination, rate);
        left.extend(not_worth);
        inputs.sort_by_key(|coin| coin.outpoint);
        let left_out = LeftOut {
            count: u32::try_from(left.len()).unwrap_or(u32::MAX),
            sats: left.iter().map(Coin::value).fold(0, u64::saturating_add),
        };
        let plan = build::plan(&inputs, &[], Remainder::Required(destination), 0, rate)
            .map_err(|_| OnchainWalletError::UneconomicalOutputs)?;
        let replaced_fee = Self::fee_to_beat(&rivals, &view, &inputs, rate, &plan)?;
        let held = inputs.iter().map(|coin| coin.outpoint).collect();
        Ok(Draft {
            inputs,
            payments: Vec::new(),
            plan,
            remainder: destination.clone(),
            remainder_required: true,
            remainder_ours: false,
            rate,
            kind: OnchainBroadcastKind::SendAll,
            replaces: None,
            replaced_fee,
            held,
            change: None,
            left_out,
        })
    }

    /// The pending transaction `txid` with its fee, for a fee bump of either kind.
    fn pending_transaction(
        state: &WalletState,
        txid: Txid,
    ) -> Result<(Transaction, u64), OnchainWalletError> {
        let tx = state
            .aggregate
            .find_tx(txid)
            .ok_or(OnchainWalletError::TransactionNotFound)?;
        match state_of(&state.aggregate, &tx) {
            TxState::Pending => {}
            TxState::Confirmed => return Err(OnchainWalletError::TransactionAlreadyConfirmed),
            // Known to an account, and not counted: dropped, or displaced.
            _ => return Err(OnchainWalletError::TransactionNotFound),
        }
        let fee = transaction_fee(&state.aggregate, &tx)
            .ok_or(OnchainWalletError::TransactionFeeUnknown)?;
        Ok((tx, fee))
    }

    /// The transaction `txid` with its fee when a fee bump can replace it, and whether it
    /// is one a sync dropped: the wallets do not count that one, but another node may
    /// still have it, so its retry at a higher fee is a replacement all the same.
    fn replaceable(
        state: &WalletState,
        txid: Txid,
    ) -> Result<(Transaction, u64, bool), OnchainWalletError> {
        match Self::pending_transaction(state, txid) {
            // A transaction this wallet has no record of sending may be a channel funding
            // transaction of a Lightning node on the same seed. A replacement has another
            // txid, and the channel would never open.
            Ok((tx, _))
                if state.sends.version(&txid).is_none()
                    && tx
                        .output
                        .iter()
                        .any(|output| output.script_pubkey.is_p2wsh()) =>
            {
                Err(OnchainWalletError::TransactionMayFundChannel)
            }
            Ok((tx, fee)) => Ok((tx, fee, false)),
            // A transaction with an input of someone else's has no fee the wallet knows.
            Err(OnchainWalletError::TransactionFeeUnknown) => {
                Err(OnchainWalletError::TransactionNotOwned)
            }
            Err(OnchainWalletError::TransactionNotFound) => {
                let row = state
                    .sends
                    .broadcasts
                    .get(&txid)
                    .filter(|row| row.state == OnchainBroadcastState::Dropped && !row.confirmed)
                    .ok_or(OnchainWalletError::TransactionNotFound)?;
                let view = Counted::new(&state.aggregate);
                match tx_state(&view, &row.tx) {
                    TxState::Evicted => {
                        check_parents(&view, &state.sends, &row.tx)?;
                        Ok((row.tx.as_ref().clone(), row.fee_sats, true))
                    }
                    // Another transaction of the wallet spends one of its coins by now, or
                    // a coin of a transaction it descends from.
                    TxState::Conflicted { .. } => Err(OnchainWalletError::InputsAlreadySpent),
                    TxState::Confirmed => Err(OnchainWalletError::TransactionAlreadyConfirmed),
                    TxState::Pending | TxState::NotKnown => {
                        Err(OnchainWalletError::TransactionNotFound)
                    }
                }
            }
            Err(error) => Err(error),
        }
    }

    /// The output of `original` a replacement takes its higher fee from: the one on a
    /// change keychain, the largest when a payment to one of the wallet's own change
    /// addresses makes it two, or the only output when that is this wallet's.
    fn reducible_output(state: &WalletState, original: &Transaction) -> Option<usize> {
        let change = original
            .output
            .iter()
            .enumerate()
            .filter(|(_, output)| is_our_change(&state.aggregate, &output.script_pubkey))
            .max_by_key(|(index, output)| (output.value, *index))
            .map(|(index, _)| index);
        change.or_else(|| match original.output.as_slice() {
            [only] if is_ours(&state.aggregate, &only.script_pubkey) => Some(0),
            _ => None,
        })
    }

    /// [`Self::draft_replacement_at`] at the rate asked for, or `ReplacementFeeTooLow` with
    /// the lowest rate it can be made at.
    fn draft_replacement(
        &self,
        state: &WalletState,
        txid: Txid,
        rate: FeeRate,
    ) -> Result<Draft, OnchainWalletError> {
        at_asked_rate(rate, |rate| self.draft_replacement_at(state, txid, rate))
    }

    /// Lays out the replacement of the pending transaction `txid` at `rate`: the same
    /// inputs and payments, the fee taken from its change. When that does not reach, the
    /// largest confirmed coins worth spending at `rate` are added, and a change output is
    /// made for what they leave when the original had none.
    fn draft_replacement_at(
        &self,
        state: &WalletState,
        txid: Txid,
        rate: FeeRate,
    ) -> Result<Draft, OnchainWalletError> {
        let (original, original_fee, dropped) = Self::replaceable(state, txid)?;
        let mut inputs = Vec::with_capacity(original.input.len());
        for input in &original.input {
            let coin = Self::coin_at(state, input.previous_output)
                .ok_or(OnchainWalletError::TransactionNotOwned)?;
            inputs.push(coin);
        }
        let original_inputs: HashSet<OutPoint> = inputs.iter().map(|coin| coin.outpoint).collect();
        // A dropped transaction spends nothing in the wallets, so its coins are held for
        // the replacement like any other send's, and may be held by one already.
        let mut held = Vec::new();
        if dropped {
            if original_inputs
                .iter()
                .any(|outpoint| Self::is_held(state, outpoint))
            {
                return Err(OnchainWalletError::UtxoNotSpendable);
            }
            held.extend(inputs.iter().map(|coin| coin.outpoint));
        }
        if !original.is_explicitly_rbf() {
            return Err(OnchainWalletError::TransactionNotReplaceable);
        }
        // Replacing it would cancel whatever spends its outputs, a payment maybe. The fee
        // of the last transaction in that chain can be raised instead.
        if let Some(descendant_txid) = last_descendant(&state.aggregate, &original) {
            return Err(OnchainWalletError::TransactionHasDescendant {
                descendant_txid: descendant_txid.to_string(),
            });
        }
        // A node may hold another transaction this wallet handed out that spends one of
        // these coins: an earlier bump that a sync dropped, say. The replacement has to
        // beat the best paid of them, or that node refuses it.
        let view = Counted::new(&state.aggregate);
        let rivals = rivals(state, &view, Some((&original, original_fee)));
        let reducible = Self::reducible_output(state, &original);
        let payments: Vec<TxOut> = original
            .output
            .iter()
            .enumerate()
            .filter(|(index, _)| Some(*index) != reducible)
            .map(|(_, output)| output.clone())
            .collect();
        let (remainder, remainder_at, mut change) = match reducible {
            Some(index) => (original.output[index].script_pubkey.clone(), index, None),
            None => {
                let (script, account, index) = self.next_change(state);
                let at = self.change_place(payments.len() + 1);
                (script, at, Some((account, index)))
            }
        };
        // Relay rules let a replacement add confirmed coins only.
        let mut spare: Vec<Coin> = self
            .spendable_coins(state)
            .iter()
            .filter(|(_, output)| output.chain_position.is_confirmed())
            .filter(|(_, output)| !original_inputs.contains(&output.outpoint))
            .map(|(account, output)| Self::coin(state, *account, output))
            .filter(|coin| coin.is_economical(rate))
            .collect();
        // One that another stored transaction spends would make that one a rival too:
        // those come last, the ones that cost least to take first.
        let (mut spare, contested): (Vec<Coin>, Vec<Coin>) = spare
            .drain(..)
            .partition(|coin| !rivals.spends(&coin.outpoint));
        spare.sort_by_key(|coin| (std::cmp::Reverse(coin.value()), coin.outpoint));
        let fixed: Vec<OutPoint> = inputs.iter().map(|coin| coin.outpoint).collect();
        spare.extend(Self::cheapest_rivals_first(
            &rivals, &fixed, contested, rate,
        ));
        // Without an output to take the fee from and without a coin to add, the
        // transaction has nothing a bump could use. With coins that did not reach, it is
        // the funds that are short.
        let nothing_to_add = spare.is_empty();
        let mut spare = spare.into_iter();
        // The first layout that pays the rate, with how many inputs it had, kept in case
        // no larger one pays what the rivals on its coins ask either.
        let mut short_of_rivals: Option<(usize, usize, Plan)> = None;
        let plan = loop {
            let remainder = if payments.is_empty() {
                Remainder::Required(&remainder)
            } else {
                Remainder::Change(&remainder)
            };
            let layout =
                |rate: FeeRate| build::plan(&inputs, &payments, remainder, remainder_at, rate);
            let laid_out = layout(rate);
            if let Ok(plan) = &laid_out {
                if Self::funds_reach(&rivals, &view, &inputs, rate, plan, &layout) {
                    break plan.clone();
                }
                if short_of_rivals.is_none() {
                    short_of_rivals = Some((inputs.len(), held.len(), plan.clone()));
                }
            }
            match (spare.next(), short_of_rivals.take()) {
                (Some(coin), first) => {
                    short_of_rivals = first;
                    held.push(coin.outpoint);
                    inputs.push(coin);
                }
                (None, Some((spent, kept, plan))) => {
                    inputs.truncate(spent);
                    held.truncate(kept);
                    break plan;
                }
                (None, None) if reducible.is_none() && nothing_to_add => {
                    return Err(OnchainWalletError::NoChangeOutput)
                }
                (None, None) => return Err(OnchainWalletError::InsufficientFunds),
            }
        };
        // Worked out for the coins as they are now: an added coin can be one that another
        // dropped transaction of this wallet spends.
        let replaced_fee = Self::fee_to_beat(&rivals, &view, &inputs, rate, &plan)?;
        if plan.remainder.is_none() {
            change = None;
        }
        Ok(Draft {
            inputs,
            remainder_required: payments.is_empty(),
            payments,
            plan,
            remainder,
            remainder_ours: true,
            rate,
            kind: OnchainBroadcastKind::FeeBump,
            replaces: Some(txid),
            replaced_fee,
            held,
            change,
            left_out: LeftOut::default(),
        })
    }

    /// The outputs of the pending transaction `parent` that a child can spend: this wallet's,
    /// unspent and not held. An incoming payment counts whether or not the wallet spends
    /// unconfirmed coins of others otherwise: speeding it up is what the caller asked for.
    fn cpfp_inputs(&self, state: &WalletState, parent: Txid) -> Vec<Coin> {
        let mut coins = Vec::new();
        for (account, wallet) in state.aggregate.wallets() {
            coins.extend(
                wallet
                    .list_unspent()
                    .filter(|output| {
                        output.outpoint.txid == parent
                            && !output.is_spent
                            && !Self::is_held(state, &output.outpoint)
                    })
                    .map(|output| Self::coin(state, *account, &output)),
            );
        }
        coins.sort_by_key(|coin| coin.outpoint);
        coins.dedup_by_key(|coin| coin.outpoint);
        coins
    }

    /// [`Self::draft_child_at`] at the rate asked for, or `ReplacementFeeTooLow` with the
    /// lowest rate it can be made at: an earlier child of the same parent that a sync
    /// dropped is a transaction on the same coins.
    fn draft_child(
        &self,
        state: &WalletState,
        parent: Txid,
        rate: FeeRate,
        destination: Option<&ScriptBuf>,
    ) -> Result<Draft, OnchainWalletError> {
        at_asked_rate(rate, |rate| {
            self.draft_child_at(state, parent, rate, destination)
        })
    }

    /// Lays out a child that spends this wallet's outputs of the pending transaction
    /// `parent` into one output, at `rate` for the child itself.
    fn draft_child_at(
        &self,
        state: &WalletState,
        parent: Txid,
        rate: FeeRate,
        destination: Option<&ScriptBuf>,
    ) -> Result<Draft, OnchainWalletError> {
        match Self::pending_transaction(state, parent) {
            // The child needs the parent pending, not its fee.
            Ok(_) | Err(OnchainWalletError::TransactionFeeUnknown) => {}
            Err(error) => return Err(error),
        }
        let inputs = self.cpfp_inputs(state, parent);
        if inputs.is_empty() {
            return Err(OnchainWalletError::NoSpendableOutputs);
        }
        let view = Counted::new(&state.aggregate);
        Chain::new(&view).take_all(&inputs)?;
        // An output that costs more to spend than it holds would lower what the child has
        // left to pay with.
        let inputs: Vec<Coin> = inputs
            .into_iter()
            .filter(|coin| coin.is_economical(rate))
            .collect();
        if inputs.is_empty() {
            return Err(OnchainWalletError::UneconomicalOutputs);
        }
        let (remainder, change) = match destination {
            Some(destination) => {
                // A child spends its parent's outputs and nothing else.
                let outpoints: Vec<OutPoint> = inputs.iter().map(|coin| coin.outpoint).collect();
                Self::coins_of_unsettled_payments(
                    state,
                    &[],
                    std::slice::from_ref(destination),
                    Some(&outpoints),
                )?;
                (destination.clone(), None)
            }
            None => {
                let (script, account, index) = self.next_change(state);
                (script, Some((account, index)))
            }
        };
        // Each output is worth its own input, and together they may still leave less
        // than an output can hold after the child's fee.
        let plan = build::plan(&inputs, &[], Remainder::Required(&remainder), 0, rate)
            .map_err(|_| OnchainWalletError::UneconomicalOutputs)?;
        let replaced_fee =
            Self::fee_to_beat(&rivals(state, &view, None), &view, &inputs, rate, &plan)?;
        let held = inputs.iter().map(|coin| coin.outpoint).collect();
        Ok(Draft {
            inputs,
            payments: Vec::new(),
            plan,
            remainder_ours: change.is_some(),
            remainder,
            remainder_required: true,
            rate,
            kind: OnchainBroadcastKind::Cpfp,
            replaces: None,
            replaced_fee,
            held,
            change,
            left_out: LeftOut::default(),
        })
    }

    /// Makes the account derive its change keychain up to the index a transaction takes.
    fn derive_change(state: &mut WalletState, change: Option<(OnchainWalletAccount, u32)>) {
        let Some((account, index)) = change else {
            return;
        };
        if let Some(wallet) = state.aggregate.wallets_mut().get_mut(&account) {
            let revealed = wallet.derivation_index(KeychainKind::Internal);
            if revealed.is_none_or(|revealed| revealed < index) {
                let _ = wallet
                    .reveal_addresses_to(KeychainKind::Internal, index)
                    .count();
            }
        }
    }

    /// Signs a draft and checks the signed transaction against it.
    fn finish(state: &mut WalletState, draft: Draft) -> Result<Built, OnchainWalletError> {
        draft.check_weight()?;
        // With more sends held than the wallet derives addresses ahead, the change address
        // is one it does not know yet.
        let known = state
            .aggregate
            .wallets()
            .values()
            .any(|wallet| wallet.is_mine(draft.remainder.clone()));
        if draft.change.is_some() && !known {
            Self::derive_change(state, draft.change);
        }
        let unsigned = build::unsigned(&draft.inputs, &draft.plan, tip_height(&state.aggregate));
        // The outputs being spent are handed to the signer. Left to look each one up, it
        // walks every transaction of the wallet once per input.
        let mut psbt =
            Psbt::from_unsigned_tx(unsigned).map_err(|_| OnchainWalletError::SigningFailed)?;
        for (input, coin) in psbt.inputs.iter_mut().zip(&draft.inputs) {
            input.witness_utxo = Some(coin.txout.clone());
            input.non_witness_utxo =
                any_tx(&state.aggregate, coin.outpoint.txid).map(|tx| tx.as_ref().clone());
        }
        let tx = state
            .aggregate
            .sign_psbt_all(psbt)
            .map_err(|_| OnchainWalletError::SigningFailed)?;
        let outpoints: Vec<OutPoint> = draft.inputs.iter().map(|coin| coin.outpoint).collect();
        let (fee_sats, recipient_amount_sats) = verify_built(
            &state.aggregate,
            &tx,
            &Expect {
                payments: &draft.payments,
                inputs: &outpoints,
                remainder: &draft.remainder,
                remainder_required: draft.remainder_required,
                remainder_ours: draft.remainder_ours,
                rate: draft.rate,
                replaced_fee: draft.replaced_fee,
            },
        )?;
        Ok(Built {
            tx,
            fee_sats,
            recipient_amount_sats,
            kind: draft.kind,
            replaces: draft.replaces,
            held: draft.held,
            change: draft.change,
            left_out: draft.left_out,
        })
    }

    /// `parent` and its unconfirmed ancestors whose fees the wallet knows. An ancestor paid
    /// by inputs the wallet does not know is left out, with everything above it.
    fn ancestors(state: &WalletState, parent: &Transaction, parent_fee: u64) -> Vec<Ancestor> {
        let view = Counted::new(&state.aggregate);
        let pending_parents = |tx: &Transaction| -> Vec<Txid> {
            let mut parents: Vec<Txid> = tx
                .input
                .iter()
                .map(|input| input.previous_output.txid)
                .filter(|txid| view.is_pending(txid))
                .collect();
            parents.sort();
            parents.dedup();
            parents
        };
        let mut found = vec![Ancestor {
            txid: parent.compute_txid(),
            fee: parent_fee,
            weight: parent.weight().to_wu(),
            parents: pending_parents(parent),
        }];
        let mut seen: HashSet<Txid> = HashSet::from([parent.compute_txid()]);
        let mut at = 0;
        while let Some(parents) = found.get(at).map(|ancestor| ancestor.parents.clone()) {
            at += 1;
            for txid in parents {
                if found.len() > MAX_PACKAGE_ANCESTORS || !seen.insert(txid) {
                    continue;
                }
                let Some(ancestor) = any_tx(&state.aggregate, txid) else {
                    continue;
                };
                let Some(fee) = transaction_fee(&state.aggregate, &ancestor) else {
                    continue;
                };
                found.push(Ancestor {
                    txid,
                    fee,
                    weight: ancestor.weight().to_wu(),
                    parents: pending_parents(&ancestor),
                });
            }
        }
        found
    }

    /// The child rate that brings `parent`, the unconfirmed ancestors a miner would not
    /// take without it and the child to `target` together, and the outputs of `parent`
    /// the child spends at that rate. The child is sized for `destination`, or a change
    /// address.
    fn cpfp_rate_for_target(
        &self,
        state: &WalletState,
        parent: Txid,
        target: OnchainFeeRate,
        destination: Option<&ScriptBuf>,
    ) -> Result<OnchainFeeRate, OnchainWalletError> {
        let (parent_tx, parent_fee) = Self::pending_transaction(state, parent)?;
        let mut inputs = self.cpfp_inputs(state, parent);
        if inputs.is_empty() {
            return Err(OnchainWalletError::NoSpendableOutputs);
        }
        let script = match destination {
            Some(destination) => destination.clone(),
            None => self.next_change(state).0,
        };
        let output = [TxOut {
            value: Amount::ZERO,
            script_pubkey: script,
        }];
        let (package_fee, package_weight) = left_to_lift(
            &Self::ancestors(state, &parent_tx, parent_fee),
            target.sat_per_kwu,
        );
        // The child leaves out the outputs that cost more than they hold at its rate, and
        // a smaller child needs a higher rate to pay the same fee: so the rate is worked
        // out again until the outputs it is for are the ones worth spending at it.
        loop {
            let child_weight = build::signed_weight(&inputs, &output);
            let sat_per_kwu = cpfp_child_rate(
                package_fee,
                package_weight,
                child_weight,
                target.sat_per_kwu,
            )
            .max(MIN_FEE_RATE_SAT_PER_KWU);
            if sat_per_kwu > MAX_FEE_RATE_SAT_PER_KWU {
                return Err(OnchainWalletError::FeeRateTooHigh {
                    max_sat_per_kwu: MAX_FEE_RATE_SAT_PER_KWU,
                });
            }
            let rate = FeeRate::from_sat_per_kwu(sat_per_kwu);
            let spent = inputs.len();
            inputs.retain(|coin| coin.is_economical(rate));
            if inputs.is_empty() {
                return Err(OnchainWalletError::UneconomicalOutputs);
            }
            if inputs.len() == spent {
                // The outputs are each worth spending, and may still not pay for the
                // child's own output on top: a rate the child cannot be built at is not
                // an answer.
                let remainder = Remainder::Required(&output[0].script_pubkey);
                return match build::plan(&inputs, &[], remainder, 0, rate) {
                    Ok(_) => Ok(OnchainFeeRate { sat_per_kwu }),
                    Err(Short) => Err(OnchainWalletError::UneconomicalOutputs),
                };
            }
        }
    }

    // ── Holding coins ───────────────────────────────────────────────────

    /// Holds the coins a built transaction takes, so no other send picks them, and keeps
    /// the transaction until it is broadcast, cancelled or expired.
    fn hold(
        state: &mut WalletState,
        built: Built,
        one_shot: bool,
    ) -> Result<(u64, PreparedSummary), OnchainWalletError> {
        // No draft offers a held coin, so this only fails on a bug.
        if built
            .held
            .iter()
            .any(|outpoint| state.sends.reserved.contains_key(outpoint))
        {
            return Err(OnchainWalletError::internal(
                "a coin another send holds was picked",
            ));
        }
        let id = state.sends.next_id;
        state.sends.next_id += 1;
        for outpoint in &built.held {
            state.sends.reserved.insert(*outpoint, id);
        }
        let txid = built.tx.compute_txid();
        let weight_units = built.tx.weight().to_wu();
        let summary = PreparedSummary {
            txid,
            inputs: built
                .tx
                .input
                .iter()
                .map(|input| input.previous_output)
                .collect(),
            recipient_amount_sats: built.recipient_amount_sats,
            mining_fee_sats: built.fee_sats,
            weight_units,
            fee_rate: OnchainFeeRate {
                sat_per_kwu: rate_of(built.fee_sats, weight_units),
            },
            left_out: built.left_out,
        };
        state.sends.prepared.insert(
            id,
            Prepared {
                tx: Arc::new(built.tx),
                txid,
                kind: built.kind,
                replaces: built.replaces,
                fee_sats: built.fee_sats,
                change: built.change,
                created_at: now_secs(),
                // A send that is broadcast right away has no time to expire in.
                dispatching: one_shot,
            },
        );
        Ok((id, summary))
    }

    /// Builds one transaction under the state lock and holds its coins.
    fn prepare(
        &self,
        one_shot: bool,
        build: impl FnOnce(&Self, &WalletState) -> Result<Draft, OnchainWalletError>,
    ) -> Result<(u64, PreparedSummary), OnchainWalletError> {
        self.with_state(|state| {
            self.purge_expired(state);
            let draft = build(self, state)?;
            let built = Self::finish(state, draft)?;
            Self::hold(state, built, one_shot)
        })
    }

    // ── Broadcasting ────────────────────────────────────────────────────

    /// Writes what the wallets have staged, the side writes queued for it and `writes` in
    /// one store transaction. The rows in memory change first: memory is what the wallet
    /// acts on, and a write that fails is repeated with the next one.
    ///
    /// `effects` say what the caller did to the wallets' view. They are kept until the
    /// write that stores their change sets succeeds, which is where events for them will be
    /// written, in the same transaction.
    pub(super) fn commit(
        state: &mut WalletState,
        writes: Vec<BroadcastWrite>,
        effects: Vec<SendEffect>,
    ) -> Result<(), OnchainWalletError> {
        for write in &writes {
            match write {
                BroadcastWrite::Put(row) => {
                    state.sends.retired.remove(&row.txid);
                    state.sends.broadcasts.insert(row.txid, row.clone());
                }
                BroadcastWrite::Retire(txid) | BroadcastWrite::Dismiss(txid) => {
                    let dismissed = matches!(write, BroadcastWrite::Dismiss(_));
                    if let Some(mut row) = state.sends.broadcasts.remove(txid) {
                        // As the store gives it back: what it was is not kept.
                        row.state = OnchainBroadcastState::Accepted;
                        row.confirmed = false;
                        row.conflicted = false;
                        state
                            .sends
                            .retired
                            .insert(*txid, RetiredRow { row, dismissed });
                    } else if let Some(retired) = state.sends.retired.get_mut(txid) {
                        retired.dismissed |= dismissed;
                    }
                    state.sends.missed.remove(txid);
                }
                BroadcastWrite::Delete(txid) => {
                    state.sends.broadcasts.remove(txid);
                    state.sends.retired.remove(txid);
                    state.sends.missed.remove(txid);
                }
            }
        }
        state.sends.unwritten.extend(writes);
        state.sends.unreported.extend(effects);

        let mut accounts = Vec::new();
        let mut written = Vec::new();
        for (account, wallet) in state.aggregate.wallets() {
            let persister = state
                .aggregate
                .persisters()
                .get(account)
                .ok_or(OnchainWalletError::AccountNotRegistered)?;
            let changeset = wallet.staged().cloned();
            // A sync whose write failed left its sync time queued behind its change set.
            let side_writes = persister.queued().to_vec();
            if changeset.is_none() && side_writes.is_empty() {
                continue;
            }
            written.push((*account, changeset.is_some(), side_writes.len()));
            accounts.push(AccountWrite {
                account_id: persister.account_id(),
                changeset,
                side_writes,
            });
        }
        if accounts.is_empty() && state.sends.unwritten.is_empty() {
            Self::reported(state);
            return Ok(());
        }
        state.store.write_batch(&accounts, &state.sends.unwritten)?;
        // Only now are the change sets stored, so only now may the wallets forget them.
        for wallet in state.aggregate.wallets_mut().values_mut() {
            wallet.take_staged();
        }
        for (account, changeset, side_writes) in written {
            if let Some(persister) = state.aggregate.persisters_mut().get_mut(&account) {
                if persister.stored(changeset, side_writes) {
                    if let Err(error) = state.store.compact(persister.account_id()) {
                        log::warn!("onchain wallet: change sets were not compacted: {error}");
                    }
                }
            }
        }
        state.sends.unwritten.clear();
        Self::reported(state);
        Ok(())
    }

    /// [`Self::commit`] of row changes the caller reports as failed when the write fails:
    /// the rows in memory are put back, so the wallet does not act on what the caller was
    /// told did not happen.
    fn commit_or_rewind(
        state: &mut WalletState,
        writes: Vec<BroadcastWrite>,
    ) -> Result<(), OnchainWalletError> {
        let mark = state.sends.mark();
        Self::commit(state, writes, Vec::new()).inspect_err(|_| state.sends.rewind(mark))
    }

    /// The effects whose change sets are stored now. Nothing listens yet.
    fn reported(state: &mut WalletState) {
        let effects = std::mem::take(&mut state.sends.unreported);
        if !effects.is_empty() {
            log::debug!("onchain wallet: {} send effects stored", effects.len());
        }
        #[cfg(test)]
        state.sends.reported_for_test.extend(effects);
    }

    /// A "last seen" time that puts `tx` ahead of everything it conflicts with and past its
    /// own earlier eviction, so the wallets count it.
    fn last_seen_for(aggregate: &Aggregate, tx: &Transaction, now: u64) -> u64 {
        let txid = tx.compute_txid();
        let mut last_seen = now;
        for wallet in aggregate.wallets().values() {
            let graph = wallet.tx_graph();
            if let Some(evicted) = graph.get_last_evicted(txid) {
                last_seen = last_seen.max(evicted.saturating_add(1));
            }
            for input in &tx.input {
                for spender in graph.outspends(input.previous_output) {
                    if *spender == txid {
                        continue;
                    }
                    let seen = graph.get_tx_node(*spender).and_then(|node| node.last_seen);
                    if let Some(seen) = seen {
                        last_seen = last_seen.max(seen.saturating_add(1));
                    }
                }
            }
        }
        last_seen
    }

    /// Checks that a held transaction can still be sent: the transaction it replaces is
    /// still pending with nothing spending its outputs, and every other coin is still held
    /// for it and unspent. Of several fee bumps prepared for one transaction, the first to
    /// be broadcast passes; the others find their original replaced.
    fn check_sendable(
        state: &WalletState,
        id: u64,
        prepared: &Prepared,
    ) -> Result<(), OnchainWalletError> {
        let view = Counted::new(&state.aggregate);
        let replaced = match prepared.replaces {
            Some(replaces) => {
                let pending = any_tx(&state.aggregate, replaces)
                    .filter(|original| tx_state(&view, original) == TxState::Pending);
                match pending {
                    Some(original) => {
                        // A payment made from its change since the bump was prepared, say.
                        if let Some(descendant_txid) = last_descendant(&state.aggregate, &original)
                        {
                            return Err(OnchainWalletError::TransactionHasDescendant {
                                descendant_txid: descendant_txid.to_string(),
                            });
                        }
                        original
                            .input
                            .iter()
                            .map(|input| input.previous_output)
                            .collect::<HashSet<OutPoint>>()
                    }
                    // A dropped transaction spends nothing in the wallets, so its
                    // replacement holds every coin itself.
                    None if state
                        .sends
                        .broadcasts
                        .get(&replaces)
                        .is_some_and(|row| row.state == OnchainBroadcastState::Dropped) =>
                    {
                        HashSet::new()
                    }
                    None => return Err(OnchainWalletError::InputsAlreadySpent),
                }
            }
            None => HashSet::new(),
        };
        // Read once: asked about one output, a wallet walks all its transactions.
        let unspent: HashSet<OutPoint> = state
            .aggregate
            .wallets()
            .values()
            .flat_map(|wallet| wallet.list_unspent())
            .filter(|output| !output.is_spent)
            .map(|output| output.outpoint)
            .collect();
        for input in &prepared.tx.input {
            let outpoint = input.previous_output;
            if replaced.contains(&outpoint) {
                continue;
            }
            if state.sends.reserved.get(&outpoint) != Some(&id) {
                return Err(OnchainWalletError::InputsAlreadySpent);
            }
            if !unspent.contains(&outpoint) {
                return Err(OnchainWalletError::InputsAlreadySpent);
            }
        }
        Ok(())
    }

    /// Step one of a broadcast, under the state lock: puts the transaction into the wallets
    /// and stores it with its row. After this the store knows the transaction whatever
    /// happens next.
    fn record_before_broadcast(&self, id: u64) -> Result<Recorded, OnchainWalletError> {
        self.with_state(|state| {
            let prepared = state
                .sends
                .prepared
                .remove(&id)
                .ok_or(OnchainWalletError::PreparedSendExpired)?;
            let recorded = Self::record(state, id, &prepared);
            // Recorded, its coins are spent in the wallets; refused, they are free again.
            state.sends.release(id);
            let last_seen = recorded?;
            state.sends.begin_attempt(prepared.txid);
            Ok(Recorded {
                tx: Arc::clone(&prepared.tx),
                last_seen,
                fee_sats: prepared.fee_sats,
            })
        })
    }

    fn record(
        state: &mut WalletState,
        id: u64,
        prepared: &Prepared,
    ) -> Result<u64, OnchainWalletError> {
        // A row means this very transaction was handed to a server before. A refusal of
        // this copy would not say the first one is gone, so it is not a new send: the row
        // is what a retry goes through.
        if state.sends.broadcasts.contains_key(&prepared.txid) {
            return Err(OnchainWalletError::TransactionAlreadyBroadcast {
                txid: prepared.txid.to_string(),
            });
        }
        Self::check_sendable(state, id, prepared)?;
        let now = now_secs();
        let mark = state.sends.mark();
        let mut writes = Vec::new();
        // The payments the transaction is a version of. A fee bump makes no new payment:
        // it spends every coin of the one it replaces. Anything else is checked against
        // the payments to its addresses as they stand now, which may not be as they stood
        // when it was built.
        let payments = match (prepared.kind, prepared.replaces) {
            (OnchainBroadcastKind::FeeBump, Some(replaced)) => {
                match state.sends.version(&replaced) {
                    Some(row) => row.payments.clone(),
                    None => {
                        // A pending transaction this wallet has no row for. It is tracked
                        // from here on: it can confirm for as long as its replacement can.
                        if let Some(tx) = state.aggregate.find_tx(replaced) {
                            let fee_sats = transaction_fee(&state.aggregate, &tx).unwrap_or(0);
                            writes.push(BroadcastWrite::Put(BroadcastRow {
                                txid: replaced,
                                tx: Arc::new(tx),
                                state: OnchainBroadcastState::Accepted,
                                kind: OnchainBroadcastKind::Send,
                                replaces: None,
                                fee_sats,
                                created_at: now,
                                last_attempt_at: now,
                                attempts: 0,
                                confirmed: false,
                                conflicted: false,
                                payments: vec![replaced],
                            }));
                        }
                        vec![replaced]
                    }
                }
            }
            _ => {
                let scripts: Vec<ScriptBuf> = prepared
                    .tx
                    .output
                    .iter()
                    .map(|output| output.script_pubkey.clone())
                    .collect();
                let inputs: Vec<OutPoint> = prepared
                    .tx
                    .input
                    .iter()
                    .map(|input| input.previous_output)
                    .collect();
                let (_, unsettled) =
                    Self::coins_of_unsettled_payments(state, &[], &scripts, Some(&inputs))?;
                if unsettled.is_empty() {
                    vec![prepared.txid]
                } else {
                    unsettled
                }
            }
        };
        // The wallet's own transaction counts towards the bound a server's must keep.
        let known: u128 = state.aggregate.wallets().values().map(output_total).sum();
        let added: u128 = prepared
            .tx
            .output
            .iter()
            .map(|output| u128::from(output.value.to_sat()))
            .sum();
        if known + added > MAX_WALLET_OUTPUT_SATS {
            return Err(OnchainWalletError::internal(
                "the wallet's transactions are worth more than all bitcoin",
            ));
        }

        let displaced = prepared
            .replaces
            .filter(|replaces| state.aggregate.find_tx(*replaces).is_some());
        // The change address is the wallet's from here on, whatever the server says.
        Self::derive_change(state, prepared.change);
        let last_seen = Self::last_seen_for(&state.aggregate, &prepared.tx, now);
        for wallet in state.aggregate.wallets_mut().values_mut() {
            wallet.apply_unconfirmed_txs([(Arc::clone(&prepared.tx), last_seen)]);
        }
        // Later than the row of a transaction it replaces that is stored with it.
        let adopted = writes
            .iter()
            .any(|write| matches!(write, BroadcastWrite::Put(_)));
        let created_at = state
            .sends
            .created_at_for(&payments, now)
            .max(now.saturating_add(u64::from(adopted)));
        let row = BroadcastRow {
            txid: prepared.txid,
            tx: Arc::clone(&prepared.tx),
            state: OnchainBroadcastState::Unknown,
            kind: prepared.kind,
            replaces: prepared.replaces,
            fee_sats: prepared.fee_sats,
            created_at,
            last_attempt_at: now,
            attempts: 1,
            confirmed: false,
            conflicted: false,
            payments,
        };
        let effect = match displaced {
            Some(replaced) => SendEffect::Replaced {
                replaced,
                by: prepared.txid,
            },
            None => SendEffect::Added {
                txid: prepared.txid,
            },
        };
        writes.push(BroadcastWrite::Put(row));
        let stored = if state_of(&state.aggregate, &prepared.tx) == TxState::Pending {
            Self::commit(state, writes, vec![effect])
        } else {
            // A confirmed transaction spends one of the inputs.
            Err(OnchainWalletError::InputsAlreadySpent)
        };
        if let Err(error) = stored {
            // Nothing was sent, so the transaction is taken out again and no row is ever
            // written: the rows are as they were, a retired one of this txid included.
            // What is staged goes out with the next write and stores the transaction as
            // dropped.
            Self::evict(state, prepared.txid, last_seen);
            state.sends.rewind(mark);
            return Err(error);
        }
        Ok(last_seen)
    }

    /// Takes `txid` out of every account that has it, whether the account counts it at
    /// the moment or not.
    ///
    /// `Wallet::apply_evicted_txs` leaves a transaction alone that the wallet does not
    /// count just then, one that stands behind a transaction spending the same coin.
    /// Such a transaction would be back as soon as the one in front of it is gone: a
    /// refused send behind the fee bump that went out while it waited, or an original
    /// in an account that still counts its dropped bump. So the eviction is written as
    /// an update, which is applied whatever the wallet counts.
    fn evict(state: &mut WalletState, txid: Txid, last_seen: u64) {
        let now = now_secs();
        // An account counts a transaction while it counts one that spends from it. It
        // can hold such a one that the wallet as a whole does not count: a transaction
        // that lost to a block only another account knows of. Without its parent no
        // node has it, so it goes out with the parent. One the wallet counts stays, and
        // keeps the parent: a child whose broadcast is on its way.
        let mut updates = Vec::new();
        {
            let view = Counted::new(&state.aggregate);
            for (account, wallet) in state.aggregate.wallets() {
                let graph = wallet.tx_graph();
                if graph.get_tx_node(txid).is_none() {
                    continue;
                }
                let mut tx_update = bdk_chain::TxUpdate::default();
                tx_update.evicted_ats.insert((txid, last_seen.max(now)));
                let below: Vec<Txid> = graph
                    .walk_descendants(txid, |_, descendant| Some(descendant))
                    .collect();
                for descendant in below {
                    let Some(seen) = graph
                        .get_tx_node(descendant)
                        .and_then(|node| node.last_seen)
                    else {
                        continue;
                    };
                    let out = graph
                        .get_last_evicted(descendant)
                        .is_some_and(|evicted| evicted >= seen);
                    if !out && !view.counts(&descendant) {
                        tx_update.evicted_ats.insert((descendant, seen.max(now)));
                    }
                }
                updates.push((*account, tx_update));
            }
        }
        for (account, tx_update) in updates {
            let Some(wallet) = state.aggregate.wallets_mut().get_mut(&account) else {
                continue;
            };
            let update = bdk_wallet::Update {
                tx_update,
                ..Default::default()
            };
            // Without a chain in it, an update cannot fail to connect.
            if wallet.apply_update(update).is_err() {
                log::warn!("onchain wallet: an eviction was not applied");
            }
        }
    }

    /// Takes the tracked transaction of `row` out of the wallets and applies `writes`, which
    /// delete or retire the row, in one stored write. A tracked transaction that the
    /// wallets counted only through this one, one that a sync found the server without
    /// while its child was on the way, is marked dropped in the same write. `Err` means
    /// nothing changed: the transactions count as they did and the rows are as they were,
    /// in memory and in the store.
    fn take_back(
        state: &mut WalletState,
        row: &BroadcastRow,
        last_seen: u64,
        mut writes: Vec<BroadcastWrite>,
    ) -> Result<(), OnchainWalletError> {
        let txid = row.txid;
        // A transaction the wallets count through one that spends its outputs cannot be
        // taken out alone.
        if let Some(descendant_txid) = last_descendant(&state.aggregate, &row.tx) {
            return Err(OnchainWalletError::TransactionHasDescendant {
                descendant_txid: descendant_txid.to_string(),
            });
        }
        let pending = |state: &WalletState| -> HashSet<Txid> {
            let view = Counted::new(&state.aggregate);
            state
                .sends
                .broadcasts
                .values()
                .filter(|other| tx_state(&view, &other.tx) == TxState::Pending)
                .map(|other| other.txid)
                .collect()
        };
        let before = pending(state);
        let counted = before.contains(&txid);
        let mark = state.sends.mark();
        let mut effects = Vec::new();
        if counted {
            Self::evict(state, txid, last_seen);
            let restored = row
                .replaces
                .filter(|replaced| state.aggregate.find_tx(*replaced).is_some());
            effects.push(SendEffect::Evicted { txid, restored });
        } else if matches!(
            state_of(&state.aggregate, &row.tx),
            TxState::Conflicted { .. }
        ) {
            // Behind another transaction, pending or in a block: a fee bump of it that
            // went out while its own answer was awaited, or a block the wallet had not
            // seen when it built this one. Out as well, or it counts again when the one
            // in front is dropped or its block is reorganised away, with no row to
            // settle it by.
            Self::evict(state, txid, last_seen);
        }
        let after = pending(state);
        let stored = if after.contains(&txid) {
            Err(OnchainWalletError::internal(
                "the wallets still count a transaction that was taken out",
            ))
        } else {
            let view = Counted::new(&state.aggregate);
            let mut orphaned: Vec<BroadcastRow> = state
                .sends
                .broadcasts
                .values()
                .filter(|other| other.txid != txid)
                .filter(|other| before.contains(&other.txid) && !after.contains(&other.txid))
                .filter(|other| tx_state(&view, &other.tx) != TxState::Confirmed)
                .cloned()
                .collect();
            orphaned.sort_by_key(|other| (other.created_at, other.txid));
            for mut other in orphaned {
                other.state = OnchainBroadcastState::Dropped;
                other.confirmed = false;
                writes.push(BroadcastWrite::Put(other));
            }
            Self::commit(state, writes, effects)
        };
        if let Err(error) = stored {
            state.sends.rewind(mark);
            if counted {
                let seen = Self::last_seen_for(&state.aggregate, &row.tx, now_secs());
                for wallet in state.aggregate.wallets_mut().values_mut() {
                    wallet.apply_unconfirmed_txs([(Arc::clone(&row.tx), seen)]);
                }
            }
            return Err(error);
        }
        Ok(())
    }

    /// Step three of a broadcast, under the state lock again: records what the server said
    /// and decides what the caller is told.
    ///
    /// `Rejected` is returned only when the wallet took the transaction back: it is out of
    /// the wallets, its row is deleted, and both are stored. A refusal the wallet did not
    /// act on is `Unknown`: the transaction stays with its row, and a sync settles it. So
    /// is every answer that could not be recorded, because the write failed, something
    /// panicked or the wallet was stopped meanwhile; only "accepted" is passed on as it is.
    fn record_after_broadcast(
        &self,
        recorded: &Recorded,
        reply: BroadcastReply,
    ) -> OnchainSendResult {
        let tx = &recorded.tx;
        let txid = tx.compute_txid();
        let fee_sats = recorded.fee_sats;
        let id = txid.to_string();
        let accepted = || OnchainSendResult::Accepted {
            txid: id.clone(),
            fee_sats,
        };
        let unknown = || OnchainSendResult::Unknown {
            txid: id.clone(),
            fee_sats,
        };
        let mut result = None;
        let stored = catch_panic(
            || {
                self.with_state(|state| {
                    state.sends.end_attempt(txid);
                    let Some(mut row) = state.sends.broadcasts.get(&txid).cloned() else {
                        // The row is gone: a fee bump of the transaction went out
                        // meanwhile and carries the payment, or a sync settled it. Its
                        // coins are not free, so a refusal is not passed on as one.
                        result = Some(match reply {
                            BroadcastReply::Accepted => accepted(),
                            _ => unknown(),
                        });
                        return Ok(());
                    };
                    // A fee bump of it that was handed over meanwhile spends its coins.
                    let bumped = state.sends.broadcasts.values().any(|other| {
                        other.replaces == Some(txid) && other.kind == OnchainBroadcastKind::FeeBump
                    });
                    // A sync found the transaction at the server while this call waited.
                    let listed_by_server =
                        row.state == OnchainBroadcastState::Accepted || row.confirmed;
                    // The grace before a sync may drop it counts from the end of the attempt.
                    row.last_attempt_at = now_secs();
                    match reply {
                        BroadcastReply::Accepted => {
                            result = Some(accepted());
                            // A sync that ran meanwhile may have put the replaced
                            // transaction back in front; the server now has this one.
                            let seen = Self::last_seen_for(&state.aggregate, tx, now_secs());
                            for wallet in state.aggregate.wallets_mut().values_mut() {
                                wallet.apply_unconfirmed_txs([(Arc::clone(tx), seen)]);
                            }
                            row.state = OnchainBroadcastState::Accepted;
                            // The server has it now: a sync that missed it before says
                            // nothing any more.
                            state.sends.missed.remove(&txid);
                            // What it took the place of is tracked no more: the
                            // transaction it replaced, and a dropped one of the same
                            // payment whose coin it spends.
                            let replaced = state.sends.replaced_in_payment(&row);
                            let mut writes = vec![BroadcastWrite::Put(row)];
                            writes.extend(
                                replaced
                                    .into_iter()
                                    .filter(|(_, tracked)| *tracked)
                                    .map(|(other, _)| BroadcastWrite::Retire(other)),
                            );
                            Self::commit(state, writes, Vec::new())
                        }
                        // The refusal of the only copy ever sent: nothing of it is in the
                        // network through this wallet.
                        BroadcastReply::Rejected(reason)
                            if row.attempts <= 1 && !listed_by_server && !bumped =>
                        {
                            // Until the wallet has taken it back and stored that, the
                            // transaction is still there after a restart.
                            result = Some(unknown());
                            let writes = vec![BroadcastWrite::Delete(txid)];
                            Self::take_back(state, &row, recorded.last_seen, writes)?;
                            result = Some(OnchainSendResult::Rejected {
                                txid: id.clone(),
                                reason,
                            });
                            Ok(())
                        }
                        // A refusal of a transaction the server lists, or after another
                        // attempt, can be about another copy of it ("inputs spent", by
                        // itself), so it frees nothing. Nor does the refusal of one whose
                        // fee bump went out: the bump spends its coins, and the row stays
                        // until the bump is settled.
                        BroadcastReply::Rejected(_) | BroadcastReply::Unknown => {
                            result = Some(if listed_by_server {
                                // The server has it, whatever it said to this copy.
                                accepted()
                            } else {
                                unknown()
                            });
                            Self::commit(state, vec![BroadcastWrite::Put(row)], Vec::new())
                        }
                    }
                })
            },
            OnchainWalletError::internal,
        );
        if let Err(error) = stored {
            log::warn!("onchain wallet: a broadcast's outcome was not stored");
            log::debug!("onchain wallet: outcome not stored: {error}");
        }
        result.unwrap_or_else(|| match reply {
            BroadcastReply::Accepted => accepted(),
            BroadcastReply::Rejected(_) | BroadcastReply::Unknown => unknown(),
        })
    }

    /// A checked connection for one broadcast, or the error of the server that does not
    /// answer. The transaction is not stored before this passed, so an unreachable server
    /// leaves nothing behind.
    ///
    /// How long a send waits before it fails here, with the Electrum timeout of 10 s and a
    /// server that takes connections without answering: 10 s, with or without a kept
    /// connection (measured by `a_server_that_never_answers_fails_a_send_in_one_timeout`).
    /// A connection that is refused or breaks is tried once more; a timeout is not, which
    /// would make it 20 s and more. Once the transaction is handed over, a missing answer
    /// ends the send as `Unknown` after another 10 s.
    fn live_source(&self) -> Result<Box<dyn Broadcaster>, OnchainWalletError> {
        let superseded = |error| match error {
            OnchainWalletError::SyncSuperseded => OnchainWalletError::Connection {
                reason: "the Electrum server changed while connecting".into(),
            },
            other => other,
        };
        let (source, generation) = self.chain_source().map_err(superseded)?;
        match source.open_broadcast() {
            Ok(broadcaster) => Ok(broadcaster),
            Err(error) => {
                if !needs_reconnect(&error) {
                    return Err(error);
                }
                if matches!(error, OnchainWalletError::Timeout) {
                    // A server that does not answer already cost one timeout, and a
                    // second try would cost at least one more. The kept connection goes,
                    // so the next call starts with a new one.
                    self.drop_chain_source(generation);
                    return Err(error);
                }
                // The server may have been away for a moment, as while the app was in the
                // background. Nothing was sent, so trying once more is safe.
                self.drop_chain_source(generation);
                let (source, generation) = self.chain_source().map_err(superseded)?;
                match source.open_broadcast() {
                    Ok(broadcaster) => Ok(broadcaster),
                    Err(error) => {
                        self.drop_chain_source(generation);
                        Err(error)
                    }
                }
            }
        }
    }

    /// Hands `tx` to the server once, with no lock held, on a connection no other send
    /// uses. A panic below counts as no answer.
    fn hand_over(broadcaster: Box<dyn Broadcaster>, tx: &Transaction) -> BroadcastReply {
        catch_panic(|| Ok::<_, ()>(broadcaster.broadcast(tx)), |_| ())
            .unwrap_or(BroadcastReply::Unknown)
    }

    /// Lets go of the prepared send `id` after a failure before anything was handed over:
    /// forgets it, or leaves it prepared to be tried again. Returns whether it is still
    /// prepared.
    fn let_go(&self, id: u64, discard: bool) -> bool {
        self.with_state(|state| {
            if discard {
                Self::discard_prepared(state, id);
                return Ok(false);
            }
            match state.sends.prepared.get_mut(&id) {
                Some(prepared) => {
                    prepared.dispatching = false;
                    Ok(true)
                }
                None => Ok(false),
            }
        })
        .unwrap_or(false)
    }

    /// Broadcasts the prepared send `id`. `Err` means nothing was handed to a server; the
    /// flag with it says whether the send is still prepared and can be tried again. Once
    /// the transaction was handed over the caller gets the outcome, `Unknown` at worst.
    fn dispatch(
        &self,
        id: u64,
        one_shot: bool,
    ) -> Result<OnchainSendResult, (OnchainWalletError, bool)> {
        #[cfg(test)]
        if self.panic_in_dispatch.swap(false, Ordering::SeqCst) {
            panic!("the broadcast blew up before anything was sent");
        }
        self.with_state(|state| {
            self.purge_expired(state);
            match state.sends.prepared.get_mut(&id) {
                Some(prepared) => {
                    prepared.dispatching = true;
                    Ok(())
                }
                None => Err(OnchainWalletError::PreparedSendExpired),
            }
        })
        .map_err(|error| (error, false))?;

        // A panic in the connection's code must not leave the coins held for a send that
        // will never go out.
        let live = catch_panic(|| Ok(self.live_source()), OnchainWalletError::internal);
        let broadcaster = match live {
            Ok(Ok(live)) => live,
            Ok(Err(error)) => {
                let kept = self.let_go(id, one_shot);
                return Err((error, kept));
            }
            Err(panic) => {
                let kept = self.let_go(id, one_shot);
                return Err((panic, kept));
            }
        };

        let recorded = catch_panic(
            || self.record_before_broadcast(id),
            OnchainWalletError::internal,
        );
        let recorded = match recorded {
            Ok(recorded) => recorded,
            Err(error) => {
                self.let_go(id, true);
                return Err((error, false));
            }
        };
        let reply = Self::hand_over(broadcaster, &recorded.tx);
        Ok(self.record_after_broadcast(&recorded, reply))
    }

    fn send_now(
        &self,
        build: impl FnOnce(&Self, &WalletState) -> Result<Draft, OnchainWalletError>,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        let (id, _) = self.prepare(true, build)?;
        self.dispatch(id, true).map_err(|(error, _)| error)
    }

    /// The transactions the wallets count that spend an input of `tx`.
    fn counted_conflicts(view: &Counted<'_>, tx: &Transaction) -> HashSet<Txid> {
        let txid = tx.compute_txid();
        let mut conflicts = HashSet::new();
        for wallet in view.aggregate().wallets().values() {
            for input in &tx.input {
                for spender in wallet.tx_graph().outspends(input.previous_output) {
                    if *spender != txid && view.counts(spender) {
                        conflicts.insert(*spender);
                    }
                }
            }
        }
        conflicts
    }

    /// The transaction `txid` when it can be handed to a server again, with its row when
    /// the wallet broadcast it and whether the wallets count it now. One they do not count
    /// is refused when putting it back would change anything else they count.
    fn rebroadcastable(
        &self,
        state: &WalletState,
        txid: Txid,
    ) -> Result<(Arc<Transaction>, Option<BroadcastRow>, bool), OnchainWalletError> {
        let row = state.sends.broadcasts.get(&txid).cloned();
        let tx = match &row {
            Some(row) => Arc::clone(&row.tx),
            None => Arc::new(
                state
                    .aggregate
                    .find_tx(txid)
                    .ok_or(OnchainWalletError::TransactionNotFound)?,
            ),
        };
        let view = Counted::new(&state.aggregate);
        match tx_state(&view, &tx) {
            TxState::Pending => Ok((tx, row, true)),
            TxState::Confirmed => Err(OnchainWalletError::TransactionAlreadyConfirmed),
            TxState::Conflicted { confirmed: true } => Err(OnchainWalletError::InputsAlreadySpent),
            // A fee bump the transaction it replaces is in front of again, as after a
            // lost answer: sending it again is the same replacement. Against any other
            // transaction of the wallet it would be a double spend of the wallet's own.
            TxState::Conflicted { confirmed: false } => {
                check_parents(&view, &state.sends, &tx)?;
                let replaces = row.as_ref().and_then(|row| row.replaces);
                let conflicts = Self::counted_conflicts(&view, &tx);
                let only_replaced = !conflicts.is_empty()
                    && replaces
                        .is_some_and(|replaces| conflicts.iter().all(|other| *other == replaces));
                if only_replaced {
                    // Putting it back cancels the transaction it replaces, and with that
                    // one whatever was paid from its outputs since.
                    let replaced = replaces.and_then(|replaces| any_tx(&state.aggregate, replaces));
                    if let Some(descendant_txid) =
                        replaced.and_then(|replaced| last_descendant(&state.aggregate, &replaced))
                    {
                        return Err(OnchainWalletError::TransactionHasDescendant {
                            descendant_txid: descendant_txid.to_string(),
                        });
                    }
                    Ok((tx, row, false))
                } else {
                    Err(OnchainWalletError::InputsAlreadySpent)
                }
            }
            // Dropped: its coins are free in the wallets, unless a prepared send holds one.
            TxState::Evicted if row.is_some() => {
                check_parents(&view, &state.sends, &tx)?;
                if tx
                    .input
                    .iter()
                    .any(|input| Self::is_held(state, &input.previous_output))
                {
                    return Err(OnchainWalletError::UtxoNotSpendable);
                }
                Ok((tx, row, false))
            }
            // Of an account that is not loaded now: the stored transaction is what there
            // is, and a server says whether it still stands.
            TxState::NotKnown if row.is_some() => Ok((tx, row, false)),
            TxState::Evicted | TxState::NotKnown => Err(OnchainWalletError::TransactionNotFound),
        }
    }

    fn rebroadcast_blocking(
        &self,
        txid: Txid,
    ) -> Result<OnchainRebroadcastResult, OnchainWalletError> {
        // Checked before the network is touched.
        self.read_sends(|state| self.rebroadcastable(state, txid).map(|_| ()))?;
        let broadcaster = catch_panic(|| self.live_source(), OnchainWalletError::internal)?;
        // Counted before the server sees it, so a sync that started earlier does not drop
        // the transaction on what the server said before this attempt.
        let tx = self.with_state(|state| {
            self.purge_expired(state);
            let (tx, row, counted) = self.rebroadcastable(state, txid)?;
            let Some(before) = row else {
                return Ok(tx);
            };
            let mut effects = Vec::new();
            let mut seen = now_secs();
            // No loaded account knows it: nothing is put back into a wallet, and no
            // wallet says whether its coins are still there.
            let unknown = state_of(&state.aggregate, &tx) == TxState::NotKnown;
            if !counted && !unknown {
                // Back into the wallets, in front of what it replaces: its coins are spent
                // again before the server sees it.
                let displaced = before
                    .replaces
                    .filter(|replaces| state.aggregate.find_tx(*replaces).is_some());
                seen = Self::last_seen_for(&state.aggregate, &tx, seen);
                for wallet in state.aggregate.wallets_mut().values_mut() {
                    wallet.apply_unconfirmed_txs([(Arc::clone(&tx), seen)]);
                }
                effects.push(match displaced {
                    Some(replaced) => SendEffect::Replaced { replaced, by: txid },
                    None => SendEffect::Added { txid },
                });
            }
            let mut row = before.clone();
            row.attempts = row.attempts.saturating_add(1);
            row.last_attempt_at = now_secs();
            if row.state == OnchainBroadcastState::Dropped {
                row.state = OnchainBroadcastState::Unknown;
            }
            let unwritten = state.sends.unwritten.len();
            let unreported = state.sends.unreported.len();
            let stored = if unknown || state_of(&state.aggregate, &tx) == TxState::Pending {
                Self::commit(state, vec![BroadcastWrite::Put(row)], effects)
            } else {
                // An input is gone for good: a transaction it came from is.
                Err(OnchainWalletError::InputsAlreadySpent)
            };
            if let Err(error) = stored {
                // Nothing was sent: as it was before the call.
                state.sends.unwritten.truncate(unwritten);
                state.sends.unreported.truncate(unreported);
                if !counted && !unknown {
                    Self::evict(state, txid, seen);
                }
                state.sends.broadcasts.insert(txid, before);
                return Err(error);
            }
            state.sends.begin_attempt(txid);
            Ok(tx)
        })?;
        let reply = Self::hand_over(broadcaster, &tx);
        let stored = catch_panic(
            || {
                self.with_state(|state| {
                    state.sends.end_attempt(txid);
                    let Some(mut row) = state.sends.broadcasts.get(&txid).cloned() else {
                        return Ok(());
                    };
                    row.last_attempt_at = now_secs();
                    let mut writes = Vec::new();
                    // A refusal of a transaction sent before does not say it is not in the
                    // network: it may have confirmed and been spent. Only a sync settles that.
                    if reply == BroadcastReply::Accepted {
                        let seen = Self::last_seen_for(&state.aggregate, &tx, now_secs());
                        for wallet in state.aggregate.wallets_mut().values_mut() {
                            wallet.apply_unconfirmed_txs([(Arc::clone(&tx), seen)]);
                        }
                        row.state = OnchainBroadcastState::Accepted;
                        // The server has it now: a sync that missed it before says
                        // nothing any more.
                        state.sends.missed.remove(&txid);
                        writes.extend(
                            state
                                .sends
                                .replaced_in_payment(&row)
                                .into_iter()
                                .filter(|(_, tracked)| *tracked)
                                .map(|(other, _)| BroadcastWrite::Retire(other)),
                        );
                    }
                    writes.insert(0, BroadcastWrite::Put(row));
                    Self::commit(state, writes, Vec::new())
                })
            },
            OnchainWalletError::internal,
        );
        if let Err(error) = stored {
            log::warn!("onchain wallet: a rebroadcast's outcome was not stored");
            log::debug!("onchain wallet: outcome not stored: {error}");
        }
        let txid = txid.to_string();
        Ok(match reply {
            BroadcastReply::Accepted => OnchainRebroadcastResult::Accepted { txid },
            BroadcastReply::Rejected(reason) => OnchainRebroadcastResult::Refused { txid, reason },
            BroadcastReply::Unknown => OnchainRebroadcastResult::Unknown { txid },
        })
    }

    fn dismiss_blocking(&self, txid: Txid) -> Result<(), OnchainWalletError> {
        let min_age = self.unknown_dismiss_age_secs.load(Ordering::Acquire);
        self.with_state(|state| {
            // The transactions of the payment it took the place of go with it when the
            // app lists none of them, so this is the only way it can give them up: the
            // retired ones, and a tracked one that lost to a transaction in a block and
            // waits for that block to be deep. One in a block itself stays: it is the
            // payment, and a settling pass would track it again at once.
            let mut writes = vec![BroadcastWrite::Dismiss(txid)];
            if let Some(row) = state.sends.version(&txid) {
                let unlisted = |other: &Txid, tracked: bool| {
                    !tracked
                        || state
                            .sends
                            .broadcasts
                            .get(other)
                            .is_some_and(|row| row.conflicted && !row.confirmed)
                };
                writes.extend(
                    state
                        .sends
                        .replaced_in_payment(row)
                        .into_iter()
                        .filter(|(other, tracked)| unlisted(other, *tracked))
                        .map(|(other, _)| BroadcastWrite::Dismiss(other)),
                );
            }
            let Some(row) = state.sends.broadcasts.get(&txid).cloned() else {
                // A transaction of a payment that the app does not list, named by
                // `DroppedBroadcastPaysAddress` when the payment has none it lists.
                return match state.sends.retired.get(&txid) {
                    Some(retired) if !retired.dismissed => Self::commit_or_rewind(state, writes),
                    _ => Err(OnchainWalletError::TransactionNotFound),
                };
            };
            if row.confirmed {
                return Err(OnchainWalletError::TransactionNotFound);
            }
            match row.state {
                // A node that kept it can still get it mined.
                OnchainBroadcastState::Dropped => Self::commit_or_rewind(state, writes),
                // No server ever said what became of it, and nodes have dropped it by now
                // unless one was told to keep it. The wallets stop counting it.
                OnchainBroadcastState::Unknown
                    if !state.sends.attempt_running(&txid)
                        && now_secs().saturating_sub(row.last_attempt_at) >= min_age =>
                {
                    let last_seen = state
                        .aggregate
                        .wallets()
                        .values()
                        .filter_map(|wallet| wallet.tx_graph().get_tx_node(txid))
                        .filter_map(|node| node.last_seen)
                        .max()
                        .unwrap_or(0);
                    Self::take_back(state, &row, last_seen, writes)
                }
                _ => Err(OnchainWalletError::invalid_input(
                    "only a dropped broadcast, or one with no known outcome for two weeks, \
                     can be dismissed",
                )),
            }
        })
    }

    // ── Settling broadcasts in a sync ───────────────────────────────────

    /// The tracked transactions the server lost, for all a sync can tell. `listed` is what
    /// the server said about each one it was asked about, and `gone` are the transactions
    /// the sync's histories lack. A transaction is lost when
    ///
    /// - no broadcast of it runs or started since the sync took its requests, and the last
    ///   one ended a while ago: a server whose index is behind its mempool would otherwise
    ///   free the coins of a payment that is on its way; and
    /// - the server said its history does not list it, or the histories lack both it and
    ///   a transaction it spends from that is lost or is not this wallet's: without the
    ///   parent no node has the child.
    pub(super) fn lost_by_server(
        &self,
        state: &WalletState,
        planned: &HashMap<Txid, Tracked>,
        listed: &HashMap<Txid, Option<Listing>>,
        gone: &HashSet<Txid>,
    ) -> HashSet<Txid> {
        let grace = self.eviction_grace_secs.load(Ordering::Acquire);
        let now = now_secs();
        let rows = &state.sends.broadcasts;
        let settled: Vec<&BroadcastRow> = rows
            .values()
            .filter(|row| !state.sends.attempt_running(&row.txid))
            .filter(|row| {
                planned.get(&row.txid).map(|tracked| tracked.attempts) == Some(row.attempts)
            })
            .filter(|row| now.saturating_sub(row.last_attempt_at) >= grace)
            .collect();
        let mut lost: HashSet<Txid> = settled
            .iter()
            .filter(|row| listed.get(&row.txid) == Some(&Some(Listing::Missing)))
            .map(|row| row.txid)
            .collect();
        loop {
            let parent_gone = |parent: &Txid| {
                lost.contains(parent) || (gone.contains(parent) && !rows.contains_key(parent))
            };
            let orphans: Vec<Txid> = settled
                .iter()
                .filter(|row| !lost.contains(&row.txid) && gone.contains(&row.txid))
                .filter(|row| {
                    !listed
                        .get(&row.txid)
                        .is_some_and(|answer| answer.is_some_and(Listing::is_listed))
                })
                .filter(|row| {
                    planned
                        .get(&row.txid)
                        .is_some_and(|tracked| tracked.parents.iter().any(parent_gone))
                })
                .map(|row| row.txid)
                .collect();
            if orphans.is_empty() {
                break;
            }
            lost.extend(orphans);
        }
        lost
    }

    /// Of the transactions a sync found the server without, the ones an earlier sync missed
    /// too, at least [`MISS_GAP_SECS`] before or before the block that is the tip now. One
    /// sync is not enough to drop a payment and free its coins, and neither are two right
    /// after each other: a server that was just restarted has an empty mempool for a
    /// moment. `seen` are the transactions this sync found the server with, and `tip` is
    /// the height the sync brings.
    ///
    /// A miss is kept until the transaction is seen again or dropped. A sync that did not
    /// ask about it, because it asks about a few per sync, says nothing either way.
    pub(super) fn lost_twice(
        &self,
        state: &mut WalletState,
        lost: HashSet<Txid>,
        seen: &HashSet<Txid>,
        tip: u32,
    ) -> HashSet<Txid> {
        let needed = self.misses_before_drop.load(Ordering::Acquire);
        let now = now_secs();
        let tip = tip.max(tip_height(&state.aggregate));
        let missed = &mut state.sends.missed;
        missed.retain(|txid, _| !seen.contains(txid));
        let mut twice = HashSet::new();
        for txid in lost {
            // A clock that was set back would make the wait for the second miss as long
            // as the step back: the miss counts from now instead.
            if let Some(miss) = missed.get_mut(&txid) {
                miss.at = miss.at.min(now);
            }
            let again = missed
                .get(&txid)
                .is_some_and(|miss| now.saturating_sub(miss.at) >= MISS_GAP_SECS || tip > miss.tip);
            if needed <= 1 || again {
                missed.remove(&txid);
                twice.insert(txid);
            } else {
                missed.entry(txid).or_insert(Miss { at: now, tip });
            }
        }
        twice
    }

    /// [`Self::settle_broadcasts`] with no word from a server: after the accounts were
    /// loaded, at opening or when one is added.
    ///
    /// Nothing is taken out of an account here. One that was unloaded for a while may
    /// still count a transaction that syncs dropped meanwhile: its entry is `Unknown`
    /// again, and since the server missed it before, one more miss drops it.
    pub(super) fn settle_loaded(&self, state: &mut WalletState) -> Result<(), OnchainWalletError> {
        let view = Counted::new(&state.aggregate);
        let dropped_before: Vec<Txid> = state
            .sends
            .broadcasts
            .values()
            .filter(|row| row.state == OnchainBroadcastState::Dropped && !row.confirmed)
            .map(|row| row.txid)
            .filter(|txid| view.is_pending(txid))
            .collect();
        for txid in dropped_before {
            state
                .sends
                .missed
                .entry(txid)
                .or_insert(Miss { at: 0, tip: 0 });
        }

        self.settle_broadcasts(
            state,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            None,
        )
    }

    /// A stored transaction that is out of the accounts it belongs to goes out of every
    /// account.
    ///
    /// An account also keeps transactions that are not its own: one that spends an output
    /// of a transaction of its own. Its syncs never ask about such a transaction, so when
    /// the account it belongs to drops it, or dropped it while this one was unloaded, it
    /// stays here, and keeps the transaction it spends from counted in this account
    /// whatever a server says. No account counts it, so taking it out changes nothing
    /// that is shown.
    fn level_evictions(state: &mut WalletState) {
        let view = Counted::new(&state.aggregate);
        let rows = state
            .sends
            .broadcasts
            .values()
            .chain(state.sends.retired.values().map(|retired| &retired.row));
        let mut kept: Vec<(Txid, u64)> = rows
            .filter(|row| tx_state(&view, &row.tx) == TxState::Evicted)
            .filter_map(|row| {
                state
                    .aggregate
                    .wallets()
                    .values()
                    .filter_map(|wallet| {
                        let seen = wallet.tx_graph().get_tx_node(row.txid)?.last_seen?;
                        let out = wallet
                            .tx_graph()
                            .get_last_evicted(row.txid)
                            .is_some_and(|evicted| evicted >= seen);
                        (!out).then_some(seen)
                    })
                    .max()
                    .map(|seen| (row.txid, seen))
            })
            .collect();
        kept.sort();
        for (txid, seen) in kept {
            Self::evict(state, txid, seen);
        }
    }

    /// Whether a sync may drop `txid` from the mempool view because the server's history
    /// lacks it. For a transaction this wallet broadcast that takes [`Self::lost_by_server`].
    pub(super) fn may_evict(state: &WalletState, txid: Txid, lost: &HashSet<Txid>) -> bool {
        !state.sends.broadcasts.contains_key(&txid) || lost.contains(&txid)
    }

    /// Brings the stored broadcasts in line with the wallets, and writes them with
    /// everything the wallets have staged in one store transaction. `observed` are the
    /// transactions a sync's updates listed, `lost` the ones the server lost
    /// ([`Self::lost_by_server`]).
    ///
    /// - In a block: the row is kept, marked confirmed and no longer listed, until the
    ///   block is six deep. A reorg that takes the transaction out again finds it tracked.
    /// - Lost to a confirmed conflict, its own or an ancestor's: kept, unlisted, until that
    ///   block is six deep, then deleted. A reorg can make the transaction valid again.
    /// - Pending and listed by the server: `Accepted`, also for one that was dropped.
    /// - No longer counted by the wallets, and the server does not have it: `Dropped`. The
    ///   row and its signed transaction stay, for a rebroadcast or a fee bump.
    /// - Replaced by a fee bump the server took: the row is retired.
    /// - Retired, and counted again: a wallet falls back to a replaced transaction when
    ///   its replacement is dropped. Listed by the server, it is tracked again, a dismissed
    ///   one too.
    /// - Counted again in this pass without the server listing it, tracked or retired:
    ///   taken out of every account, and a tracked one is `Dropped`. So is a tracked one
    ///   the server lost, and one that was dropped before. `counted_before` are the
    ///   stored transactions the wallets counted before the pass: `None` when the pass
    ///   is no sync, as when a wallet is opened, which takes nothing out.
    pub(super) fn settle_broadcasts(
        &self,
        state: &mut WalletState,
        observed: &HashSet<Txid>,
        lost: &HashSet<Txid>,
        looked_up: &HashMap<Txid, Option<Listing>>,
        counted_before: Option<&HashSet<Txid>>,
    ) -> Result<(), OnchainWalletError> {
        let last_seen = |state: &WalletState, txid: Txid| {
            state
                .aggregate
                .wallets()
                .values()
                .filter_map(|wallet| wallet.tx_graph().get_tx_node(txid))
                .filter_map(|node| node.last_seen)
                .max()
                .unwrap_or(0)
        };
        // Which stored transactions count is decided here from the server's answers, not
        // from what the wallets fall back to. Taking a transaction out brings back the one
        // it replaced: a bump of a bump falls back to the first bump, then to the
        // original. The wallets then count that one, and the server said nothing for it
        // in this pass. A pending stored transaction the server does not list is taken
        // out when
        //
        // - it is tracked and the server lost it (`lost`),
        // - it is tracked and was dropped before: nothing but a listing brings it back,
        // - the wallets did not count it before this pass, tracked or retired.
        //
        // One a counted child keeps in the wallets stays, and is not tried twice. A pass
        // that is no sync (`counted_before` is `None`) takes nothing out.
        //
        // An account takes a transaction out only while it counts it. So one that is
        // taken out here can come back: an account that still counted its replacement
        // counts it again once the replacement is out of that account too. It is then
        // found and taken out again. Each time it goes out of one account more, which
        // ends the loop.
        let drop_unlisted = |state: &mut WalletState| {
            let Some(counted_before) = counted_before else {
                return;
            };
            let mut tried: HashSet<Txid> = HashSet::new();
            let most = state
                .sends
                .broadcasts
                .len()
                .saturating_add(state.sends.retired.len())
                .saturating_mul(state.aggregate.wallets().len().max(1))
                .saturating_add(1);
            for _ in 0..most {
                let found: Vec<Txid> = {
                    let view = Counted::new(&state.aggregate);
                    let tracked = state
                        .sends
                        .broadcasts
                        .values()
                        .filter(|row| {
                            lost.contains(&row.txid)
                                || (!row.confirmed
                                    && !observed.contains(&row.txid)
                                    && (row.state == OnchainBroadcastState::Dropped
                                        || !counted_before.contains(&row.txid)))
                        })
                        .map(|row| row.txid);
                    let retired = state
                        .sends
                        .retired
                        .keys()
                        .filter(|txid| !observed.contains(*txid) && !counted_before.contains(*txid))
                        .copied();
                    let mut found: Vec<Txid> = tracked
                        .chain(retired)
                        .filter(|txid| view.is_pending(txid) && !tried.contains(txid))
                        .collect();
                    found.sort();
                    found
                };
                if found.is_empty() {
                    break;
                }
                for txid in found {
                    let seen = last_seen(state, txid);
                    Self::evict(state, txid, seen);
                    if Counted::new(&state.aggregate).is_pending(&txid) {
                        tried.insert(txid);
                    }
                }
            }
        };
        // A transaction can be out of one account and still count in another that never
        // saw what displaced it. Dropped, it is out of all of them, which can bring
        // another one back: the rows are worked out again until nothing comes back.
        let mut writes;
        let mut rounds = 0;
        loop {
            Self::level_evictions(state);
            drop_unlisted(state);
            writes = Self::settle_writes(state, observed, lost, looked_up);
            let before = state.sends.counted(&state.aggregate);
            for write in &writes {
                if let BroadcastWrite::Put(row) = write {
                    if row.state == OnchainBroadcastState::Dropped && !row.conflicted {
                        let seen = last_seen(state, row.txid);
                        Self::evict(state, row.txid, seen);
                    }
                }
            }
            rounds += 1;
            // One that came back, or one that went out with the transaction that kept it
            // in: the rows are worked out again from what counts now.
            let changed = state.sends.counted(&state.aggregate) != before;
            if !changed || rounds >= MAX_SETTLE_ROUNDS {
                break;
            }
        }
        Self::commit(state, writes, Vec::new())
    }

    fn settle_writes(
        state: &WalletState,
        observed: &HashSet<Txid>,
        lost: &HashSet<Txid>,
        looked_up: &HashMap<Txid, Option<Listing>>,
    ) -> Vec<BroadcastWrite> {
        let view = Counted::new(&state.aggregate);
        let tip = tip_height(&state.aggregate);
        let now = now_secs();
        let deep = |height: u32| tip.saturating_sub(height).saturating_add(1) >= CONFIRMATIONS_KEPT;
        // A transaction that lost to one in a block is done with once that block is deep.
        let lost_for_good = |tx: &Transaction| conflict_height(&view, tx).is_none_or(deep);
        let mut writes = Vec::new();
        // What the transactions the server has took the place of.
        let mut replaced_by_accepted: Vec<Txid> = Vec::new();
        let mut deleted: HashSet<Txid> = HashSet::new();
        // In a fixed order, so the same wallet writes the same rows.
        let mut rows: Vec<&BroadcastRow> = state.sends.broadcasts.values().collect();
        rows.sort_by_key(|row| (row.created_at, row.txid));
        // A row whose broadcast is running is settled like the others: it is never among
        // the lost, and when the server lists it already the broadcast's own answer finds
        // it accepted.
        for row in rows {
            let mut next = row.clone();
            next.conflicted = false;
            // A clock that was set back must not leave the row waiting for a time that
            // is far off: the last attempt was now at the latest.
            next.last_attempt_at = row.last_attempt_at.min(now);
            match tx_state(&view, &row.tx) {
                TxState::Confirmed => {
                    let height = view.confirmed_height(&row.txid).unwrap_or(tip);
                    if deep(height) {
                        deleted.insert(row.txid);
                        writes.push(BroadcastWrite::Delete(row.txid));
                        continue;
                    }
                    next.confirmed = true;
                    next.state = OnchainBroadcastState::Accepted;
                }
                TxState::Conflicted { confirmed: true } => {
                    if lost_for_good(&row.tx) {
                        deleted.insert(row.txid);
                        writes.push(BroadcastWrite::Delete(row.txid));
                        continue;
                    }
                    next.confirmed = false;
                    next.conflicted = true;
                    next.state = OnchainBroadcastState::Dropped;
                }
                TxState::Pending => {
                    // Out of its block again after a reorg, or seen by the server.
                    if row.confirmed || observed.contains(&row.txid) {
                        next.state = OnchainBroadcastState::Accepted;
                    } else if row.state == OnchainBroadcastState::Dropped {
                        // The wallets count it, so it is not dropped.
                        next.state = OnchainBroadcastState::Unknown;
                    }
                    next.confirmed = false;
                    if next.state == OnchainBroadcastState::Accepted {
                        replaced_by_accepted.extend(state.sends.displaced_by_listed(row));
                    }
                }
                // The sync dropped it, which [`Self::may_evict`] allowed.
                TxState::Evicted => {
                    next.confirmed = false;
                    next.state = OnchainBroadcastState::Dropped;
                }
                // Displaced by a pending transaction of the wallet: a lost fee bump behind
                // its original, a transaction behind the bump that replaced it, or a child
                // of one of those. It may still win, unless the server does not have it.
                TxState::Conflicted { confirmed: false } => {
                    next.confirmed = false;
                    if lost.contains(&row.txid)
                        || was_evicted(&state.aggregate, row.txid)
                        || row.conflicted
                    {
                        next.state = OnchainBroadcastState::Dropped;
                    }
                }
                // Of an account that is not loaded now: no wallet says where it stands,
                // so the server's answer about it does.
                TxState::NotKnown => {
                    next.conflicted = row.conflicted;
                    match looked_up.get(&row.txid).copied().flatten() {
                        Some(Listing::Confirmed { height }) => {
                            if deep(height) {
                                deleted.insert(row.txid);
                                writes.push(BroadcastWrite::Delete(row.txid));
                                continue;
                            }
                            next.confirmed = true;
                            next.conflicted = false;
                            next.state = OnchainBroadcastState::Accepted;
                        }
                        Some(Listing::Pending) => {
                            next.confirmed = false;
                            next.conflicted = false;
                            next.state = OnchainBroadcastState::Accepted;
                            replaced_by_accepted.extend(state.sends.displaced_by_listed(row));
                        }
                        Some(Listing::Missing) | None => {
                            if lost.contains(&row.txid) {
                                next.confirmed = false;
                                next.state = OnchainBroadcastState::Dropped;
                            }
                        }
                    }
                }
            }
            if next != *row {
                writes.push(BroadcastWrite::Put(next));
            }
        }
        // The server has a transaction of the payment: what it replaced is tracked no more.
        for replaced in replaced_by_accepted {
            let Some(replaced_row) = state.sends.broadcasts.get(&replaced) else {
                continue;
            };
            let counted = matches!(
                tx_state(&view, &replaced_row.tx),
                TxState::Pending | TxState::Confirmed
            );
            if !counted && deleted.insert(replaced) {
                writes.retain(
                    |write| !matches!(write, BroadcastWrite::Put(put) if put.txid == replaced),
                );
                writes.push(BroadcastWrite::Retire(replaced));
            }
        }
        // A retired transaction is kept while it can still confirm.
        let mut retired: Vec<&RetiredRow> = state.sends.retired.values().collect();
        retired.sort_by_key(|retired| retired.row.txid);
        for retired in retired {
            let row = &retired.row;
            match tx_state(&view, &row.tx) {
                TxState::Confirmed => {
                    let height = view.confirmed_height(&row.txid).unwrap_or(tip);
                    if deep(height) {
                        writes.push(BroadcastWrite::Delete(row.txid));
                    } else {
                        // It confirmed after all, and is the payment now. A dismissed
                        // one is tracked again with it.
                        let mut next = row.clone();
                        next.confirmed = true;
                        writes.push(BroadcastWrite::Put(next));
                    }
                }
                TxState::Conflicted { confirmed: true } if lost_for_good(&row.tx) => {
                    writes.push(BroadcastWrite::Delete(row.txid));
                }
                // The server lists it again: the payment has a transaction in the network.
                // A dismissed one is tracked again: the app gave it up, the network did not.
                TxState::Pending if observed.contains(&row.txid) => {
                    writes.push(BroadcastWrite::Put(row.clone()));
                }
                _ => {}
            }
        }
        writes
    }

    // ── Blocking bodies of the exported calls ───────────────────────────

    fn list_spendable_blocking(&self) -> Result<Vec<OnchainWalletUtxo>, OnchainWalletError> {
        self.read_sends(|state| {
            Ok(self
                .spendable_coins(state)
                .iter()
                .map(|(account, output)| self.utxo(*account, output))
                .collect())
        })
    }

    fn select_blocking(
        &self,
        target_amount_sats: u64,
        rate: OnchainFeeRate,
        algorithm: OnchainCoinSelectionAlgorithm,
        utxos: Option<Vec<OnchainOutPoint>>,
    ) -> Result<Vec<OnchainWalletUtxo>, OnchainWalletError> {
        let rate = fee_rate(rate)?;
        if target_amount_sats == 0 {
            return Err(OnchainWalletError::ZeroAmount);
        }
        if target_amount_sats > Amount::MAX_MONEY.to_sat() {
            return Err(OnchainWalletError::InsufficientFunds);
        }
        let among = utxos.as_deref().map(parse_outpoints).transpose()?;
        self.read_sends(|state| {
            let mut coins = self.spendable_coins(state);
            if let Some(among) = &among {
                let spendable: HashSet<OutPoint> =
                    coins.iter().map(|(_, coin)| coin.outpoint).collect();
                if among.iter().any(|outpoint| !spendable.contains(outpoint)) {
                    return Err(OnchainWalletError::UtxoNotSpendable);
                }
                coins.retain(|(_, coin)| among.contains(&coin.outpoint));
            }
            if coins.is_empty() {
                return Err(OnchainWalletError::InsufficientFunds);
            }
            // The recipient is not known here; a pay-to-taproot output is the largest
            // standard one, so a selection that pays for it pays for any.
            let mut recipient = vec![0x51, 0x20];
            recipient.extend_from_slice(&[0u8; 32]);
            let recipient = ScriptBuf::from_bytes(recipient);
            // A coin that costs its value to spend lowers what a selection can pay.
            let candidates: Vec<Candidate> = coins
                .iter()
                .map(|(account, output)| Candidate {
                    coin: Self::coin(state, *account, output),
                    output: output.clone(),
                })
                .filter(|candidate| candidate.coin.is_economical(rate))
                .collect();
            // Only its size and dust limit matter here; no address is taken.
            let change = state
                .aggregate
                .primary_wallet()
                .peek_address(KeychainKind::Internal, 0)
                .address
                .script_pubkey();
            let selected: HashSet<OutPoint> = select::with_algorithm(
                &candidates,
                target_amount_sats,
                &recipient,
                &change,
                rate,
                algorithm,
            )
            .ok_or(OnchainWalletError::InsufficientFunds)?
            .into_iter()
            .collect();
            Ok(coins
                .iter()
                .filter(|(_, coin)| selected.contains(&coin.outpoint))
                .map(|(account, coin)| self.utxo(*account, coin))
                .collect())
        })
    }

    fn total_fee_blocking(
        &self,
        address: &str,
        amount_sats: u64,
        rate: OnchainFeeRate,
        utxos: Option<Vec<OnchainOutPoint>>,
    ) -> Result<u64, OnchainWalletError> {
        let recipient = self.parse_address(address)?;
        Self::check_amount(&recipient, amount_sats)?;
        let rate = fee_rate(rate)?;
        let chosen = utxos.as_deref().map(parse_outpoints).transpose()?;
        self.with_state(|state| {
            self.purge_expired(state);
            let fee = self
                .draft_payment(state, &recipient, amount_sats, rate, chosen.as_deref())
                .and_then(|draft| draft.check_weight().map(|()| draft.plan.fee));
            match fee {
                // As ldk-node: an amount the balance covers but not with its fee on top is
                // a "send everything", and costs what that costs. An amount below what
                // that delivers is no such amount: the payment failed for which coins go
                // together, and the send of everything would not be the same payment.
                Err(OnchainWalletError::InsufficientFunds) if chosen.is_none() => {
                    let spendable: u64 = self
                        .spendable_coins(state)
                        .iter()
                        .map(|(_, coin)| coin.txout.value.to_sat())
                        .fold(0, u64::saturating_add);
                    if amount_sats > spendable {
                        return Err(OnchainWalletError::InsufficientFunds);
                    }
                    let draft = self.draft_drain(state, &recipient, rate, None)?;
                    draft.check_weight()?;
                    if amount_sats <= draft.recipient_amount() {
                        return Err(OnchainWalletError::InsufficientFunds);
                    }
                    Ok(draft.plan.fee)
                }
                other => other,
            }
        })
    }

    fn send_all_quote_blocking(
        &self,
        address: &str,
        rate: OnchainFeeRate,
        utxos: Option<Vec<OnchainOutPoint>>,
    ) -> Result<OnchainSendAllQuote, OnchainWalletError> {
        let destination = self.parse_address(address)?;
        let rate = fee_rate(rate)?;
        let chosen = utxos.as_deref().map(parse_outpoints).transpose()?;
        self.with_state(|state| {
            self.purge_expired(state);
            let draft = self.draft_drain(state, &destination, rate, chosen.as_deref())?;
            draft.check_weight()?;
            Ok(OnchainSendAllQuote {
                fee_sats: draft.plan.fee,
                recipient_amount_sats: draft.recipient_amount(),
                left_out_inputs: draft.left_out.count,
                left_out_sats: draft.left_out.sats,
            })
        })
    }

    #[allow(clippy::type_complexity)]
    fn payment_builder(
        &self,
        address: &str,
        amount_sats: u64,
        rate: OnchainFeeRate,
        utxos: Option<Vec<OnchainOutPoint>>,
    ) -> Result<
        impl FnOnce(&Self, &WalletState) -> Result<Draft, OnchainWalletError>,
        OnchainWalletError,
    > {
        let recipient = self.parse_address(address)?;
        Self::check_amount(&recipient, amount_sats)?;
        let rate = fee_rate(rate)?;
        let chosen = utxos.as_deref().map(parse_outpoints).transpose()?;
        Ok(move |wallet: &Self, state: &WalletState| {
            wallet.draft_payment(state, &recipient, amount_sats, rate, chosen.as_deref())
        })
    }

    #[allow(clippy::type_complexity)]
    fn drain_builder(
        &self,
        address: &str,
        rate: OnchainFeeRate,
        utxos: Option<Vec<OnchainOutPoint>>,
    ) -> Result<
        impl FnOnce(&Self, &WalletState) -> Result<Draft, OnchainWalletError>,
        OnchainWalletError,
    > {
        let destination = self.parse_address(address)?;
        let rate = fee_rate(rate)?;
        let chosen = utxos.as_deref().map(parse_outpoints).transpose()?;
        Ok(move |wallet: &Self, state: &WalletState| {
            wallet.draft_drain(state, &destination, rate, chosen.as_deref())
        })
    }

    #[allow(clippy::type_complexity)]
    fn replacement_builder(
        &self,
        txid: &str,
        rate: OnchainFeeRate,
    ) -> Result<
        impl FnOnce(&Self, &WalletState) -> Result<Draft, OnchainWalletError>,
        OnchainWalletError,
    > {
        let txid = parse_txid(txid)?;
        let rate = fee_rate(rate)?;
        Ok(move |wallet: &Self, state: &WalletState| wallet.draft_replacement(state, txid, rate))
    }

    /// Without a rate, asks the server for one, with no lock held.
    #[allow(clippy::type_complexity)]
    fn child_builder(
        &self,
        txid: &str,
        rate: Option<OnchainFeeRate>,
        destination_address: Option<&str>,
    ) -> Result<
        impl FnOnce(&Self, &WalletState) -> Result<Draft, OnchainWalletError>,
        OnchainWalletError,
    > {
        let parent = parse_txid(txid)?;
        let destination = destination_address
            .map(|address| self.parse_address(address))
            .transpose()?;
        let rate = match rate {
            Some(rate) => rate,
            None => self.cpfp_rate_blocking(parent, true, destination.as_ref())?,
        };
        let rate = fee_rate(rate)?;
        Ok(move |wallet: &Self, state: &WalletState| {
            wallet.draft_child(state, parent, rate, destination.as_ref())
        })
    }

    fn estimate_blocking(
        &self,
        targets: &[u16],
    ) -> Result<Vec<Option<OnchainFeeRate>>, OnchainWalletError> {
        // A stopped wallet makes no network call.
        self.read_state(|_| Ok(()))?;
        let (source, generation) = self.chain_source().map_err(|error| match error {
            OnchainWalletError::SyncSuperseded => OnchainWalletError::Connection {
                reason: "the Electrum server changed while connecting".into(),
            },
            other => other,
        })?;
        match source.estimate_fees(targets) {
            Ok(estimates) => Ok(estimates
                .into_iter()
                .map(|estimate| estimate.and_then(rate_from_btc_per_kvb))
                .collect()),
            Err(error) => {
                if needs_reconnect(&error) {
                    self.drop_chain_source(generation);
                }
                Err(error)
            }
        }
    }

    fn cpfp_rate_blocking(
        &self,
        parent: Txid,
        urgent: bool,
        destination: Option<&ScriptBuf>,
    ) -> Result<OnchainFeeRate, OnchainWalletError> {
        // Checked before the server is asked, so a wrong txid fails without the network.
        self.read_sends(|state| {
            Self::pending_transaction(state, parent)?;
            if self.cpfp_inputs(state, parent).is_empty() {
                return Err(OnchainWalletError::NoSpendableOutputs);
            }
            Ok(())
        })?;
        let target_blocks = if urgent {
            CPFP_URGENT_TARGET_BLOCKS
        } else {
            CPFP_NORMAL_TARGET_BLOCKS
        };
        let target = self
            .estimate_blocking(&[target_blocks])?
            .into_iter()
            .next()
            .flatten()
            .ok_or(OnchainWalletError::FeeEstimateUnavailable)?;
        self.read_sends(|state| self.cpfp_rate_for_target(state, parent, target, destination))
    }

    fn pending_broadcasts_blocking(
        &self,
    ) -> Result<Vec<OnchainPendingBroadcast>, OnchainWalletError> {
        self.read_state(|state| {
            let mut rows: Vec<&BroadcastRow> = state
                .sends
                .broadcasts
                .values()
                .filter(|row| !row.confirmed && !row.conflicted)
                .collect();
            rows.sort_by_key(|row| (row.created_at, row.txid));
            Ok(rows
                .into_iter()
                .map(|row| OnchainPendingBroadcast {
                    txid: row.txid.to_string(),
                    state: row.state,
                    kind: row.kind,
                    fee_sats: row.fee_sats,
                    replaces_txid: row.replaces.map(|txid| txid.to_string()),
                    created_at: row.created_at,
                    last_attempt_at: row.last_attempt_at,
                    attempts: row.attempts,
                })
                .collect())
        })
    }

    fn prepared_send(
        self: &Arc<Self>,
        id: u64,
        summary: PreparedSummary,
    ) -> Arc<PreparedOnchainSend> {
        Arc::new(PreparedOnchainSend {
            wallet: Arc::clone(self),
            id,
            summary,
            status: Mutex::new(PreparedStatus::Ready),
        })
    }

    #[cfg(test)]
    pub(in super::super) fn set_prepared_ttl_for_test(&self, secs: u64) {
        self.prepared_ttl_secs.store(secs, Ordering::Release);
    }

    #[cfg(test)]
    pub(in super::super) fn set_eviction_grace_for_test(&self, secs: u64) {
        self.eviction_grace_secs.store(secs, Ordering::Release);
    }

    #[cfg(test)]
    /// Makes the misses the syncs recorded `secs` older, as if that time had passed. A
    /// stopped wallet has none.
    pub(in super::super) fn age_misses_for_test(&self, secs: u64) {
        let aged = self.with_state(|state| {
            for miss in state.sends.missed.values_mut() {
                miss.at = miss.at.saturating_sub(secs);
            }
            Ok(())
        });
        assert!(matches!(
            aged,
            Ok(()) | Err(OnchainWalletError::WalletStopped)
        ));
    }

    #[cfg(test)]
    /// Makes the misses the syncs recorded `secs` later, as a clock set back by that
    /// much leaves them.
    pub(in super::super) fn postdate_misses_for_test(&self, secs: u64) {
        self.with_state(|state| {
            for miss in state.sends.missed.values_mut() {
                miss.at = miss.at.saturating_add(secs);
            }
            Ok(())
        })
        .unwrap();
    }

    #[cfg(test)]
    /// How many syncs in a row have to miss a transaction before it is dropped.
    pub(in super::super) fn set_misses_before_drop_for_test(&self, misses: u32) {
        self.misses_before_drop.store(misses, Ordering::Release);
    }

    /// What a sync does to the stored broadcasts once its updates are applied.
    #[cfg(test)]
    pub(in super::super) fn settle_for_test(&self) {
        self.with_state(|state| self.settle_loaded(state)).unwrap();
    }

    /// Where the change goes among `places`: anywhere, so that its place says nothing
    /// of which output it is.
    fn change_place(&self, places: usize) -> usize {
        #[cfg(test)]
        {
            let fixed = self.change_place_for_test.load(Ordering::Acquire);
            if fixed != u64::MAX {
                return usize::try_from(fixed).unwrap_or(0) % places.max(1);
            }
        }
        rand::random::<usize>() % places.max(1)
    }

    /// Puts the change of every transaction at one place, so that a history of sends
    /// gives the same transactions each time it is run.
    #[cfg(test)]
    pub(in super::super) fn set_change_place_for_test(&self, place: u64) {
        self.change_place_for_test.store(place, Ordering::Release);
    }

    /// Makes the next broadcast panic before it does anything.
    #[cfg(test)]
    pub(in super::super) fn panic_in_next_dispatch_for_test(&self) {
        self.panic_in_dispatch.store(true, Ordering::SeqCst);
    }

    /// Runs `work` with the state locked, as a call that takes long does.
    #[cfg(test)]
    pub(in super::super) fn with_state_locked_for_test(&self, work: impl FnOnce()) {
        let _guard = self.lock_state().unwrap();
        work();
    }

    #[cfg(test)]
    pub(in super::super) fn set_unknown_dismiss_age_for_test(&self, secs: u64) {
        self.unknown_dismiss_age_secs.store(secs, Ordering::Release);
    }

    /// Whether the transaction `txid` has a stored broadcast row.
    fn is_tracked(&self, txid: Txid) -> Option<bool> {
        self.read_state(|state| Ok(state.sends.broadcasts.contains_key(&txid)))
            .ok()
    }

    /// Runs the check every signed transaction passes before it is broadcast.
    #[cfg(test)]
    pub(in super::super) fn verify_for_test(
        &self,
        tx: &Transaction,
        rate: OnchainFeeRate,
        check: &VerifyForTest,
    ) -> Result<(u64, u64), OnchainWalletError> {
        let rate = fee_rate(rate)?;
        let expect = Expect {
            payments: &check.payments,
            inputs: &check.inputs,
            remainder: &check.remainder,
            remainder_required: check.remainder_required,
            remainder_ours: check.remainder_ours,
            rate,
            replaced_fee: check.replaced_fee,
        };
        self.read_state(|state| verify_built(&state.aggregate, tx, &expect))
    }

    /// The change address the next send would take, for tests.
    #[cfg(test)]
    pub(in super::super) fn next_change_for_test(&self) -> (ScriptBuf, u32) {
        self.read_state(|state| {
            let (script, _, index) = self.next_change(state);
            Ok((script, index))
        })
        .unwrap()
    }

    /// Held coins and prepared sends, for tests that check nothing leaks.
    /// What sends did to the wallets' view and a stored write covers, in order.
    #[cfg(test)]
    pub(in super::super) fn send_effects_for_test(&self) -> Vec<String> {
        let guard = self.state.lock().unwrap();
        let state = guard.as_ref().unwrap();
        let short = |txid: &Txid| txid.to_string()[..6].to_string();
        state
            .sends
            .reported_for_test
            .iter()
            .map(|effect| match effect {
                SendEffect::Added { txid } => format!("added {}", short(txid)),
                SendEffect::Replaced { replaced, by } => {
                    format!("replaced {} by {}", short(replaced), short(by))
                }
                SendEffect::Evicted { txid, restored } => format!(
                    "evicted {} restored {}",
                    short(txid),
                    restored.as_ref().map(short).unwrap_or_default()
                ),
            })
            .collect()
    }

    #[cfg(test)]
    pub(in super::super) fn held_for_test(&self) -> (usize, usize) {
        let mut guard = self.lock_state().unwrap();
        let state = guard.as_mut().unwrap();
        self.forget_freed(state);
        (state.sends.reserved.len(), state.sends.prepared.len())
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl OnchainWallet {
    /// The server's fee estimates for confirmation within each of `target_blocks`, asked
    /// for now. Nothing is cached and the wallet never asks on its own.
    pub async fn estimate_fee_rates(
        self: Arc<Self>,
        target_blocks: Vec<u32>,
    ) -> Result<Vec<OnchainFeeEstimate>, OnchainWalletError> {
        if target_blocks.is_empty() || target_blocks.len() > MAX_FEE_TARGETS {
            return Err(OnchainWalletError::invalid_input(format!(
                "between 1 and {MAX_FEE_TARGETS} confirmation targets are needed"
            )));
        }
        let mut targets = Vec::with_capacity(target_blocks.len());
        for target in &target_blocks {
            if *target == 0 || *target > MAX_FEE_TARGET_BLOCKS {
                return Err(OnchainWalletError::invalid_input(format!(
                    "a confirmation target must be between 1 and {MAX_FEE_TARGET_BLOCKS} blocks"
                )));
            }
            targets.push(*target as u16);
        }
        self.call("onchain wallet fee estimates", move |wallet| {
            let rates = wallet.estimate_blocking(&targets)?;
            Ok(target_blocks
                .into_iter()
                .zip(rates)
                .map(|(target_blocks, fee_rate)| OnchainFeeEstimate {
                    target_blocks,
                    fee_rate,
                })
                .collect())
        })
        .await
    }

    /// The outputs a send may spend now.
    pub async fn list_spendable_outputs(
        self: Arc<Self>,
    ) -> Result<Vec<OnchainWalletUtxo>, OnchainWalletError> {
        self.call("onchain wallet spendable outputs", |wallet| {
            wallet.list_spendable_blocking()
        })
        .await
    }

    /// Picks outputs that pay `target_amount_sats` and their fee at `fee_rate`, among
    /// `utxos` or all spendable ones. Nothing is held: pass the result to a send.
    pub async fn select_utxos_with_algorithm(
        self: Arc<Self>,
        target_amount_sats: u64,
        fee_rate: OnchainFeeRate,
        algorithm: OnchainCoinSelectionAlgorithm,
        utxos: Option<Vec<OnchainOutPoint>>,
    ) -> Result<Vec<OnchainWalletUtxo>, OnchainWalletError> {
        self.call("onchain wallet coin selection", move |wallet| {
            wallet.select_blocking(target_amount_sats, fee_rate, algorithm, utxos)
        })
        .await
    }

    /// The fee of sending `amount_sats` to `address`. When the spendable balance covers the
    /// amount but not its fee on top, this is the fee of sending everything.
    pub async fn calculate_total_fee(
        self: Arc<Self>,
        address: String,
        amount_sats: u64,
        fee_rate: OnchainFeeRate,
        utxos_to_spend: Option<Vec<OnchainOutPoint>>,
    ) -> Result<u64, OnchainWalletError> {
        self.call("onchain wallet fee", move |wallet| {
            wallet.total_fee_blocking(&address, amount_sats, fee_rate, utxos_to_spend)
        })
        .await
    }

    /// The fee of sending every spendable coin to `address`, or every one of
    /// `utxos_to_spend`. Coins that cost more in fee than they hold are not sent and not
    /// paid for; [`Self::quote_send_all`] says how many those are.
    pub async fn calculate_send_all_fee(
        self: Arc<Self>,
        address: String,
        fee_rate: OnchainFeeRate,
        utxos_to_spend: Option<Vec<OnchainOutPoint>>,
    ) -> Result<u64, OnchainWalletError> {
        self.call("onchain wallet send all fee", move |wallet| {
            wallet
                .send_all_quote_blocking(&address, fee_rate, utxos_to_spend)
                .map(|quote| quote.fee_sats)
        })
        .await
    }

    /// What sending every spendable coin to `address` comes to, or every one of
    /// `utxos_to_spend`: the fee, what arrives, and the coins left where they are because
    /// each costs more in fee at `fee_rate` than it holds. Nothing is held.
    pub async fn quote_send_all(
        self: Arc<Self>,
        address: String,
        fee_rate: OnchainFeeRate,
        utxos_to_spend: Option<Vec<OnchainOutPoint>>,
    ) -> Result<OnchainSendAllQuote, OnchainWalletError> {
        self.call("onchain wallet send all quote", move |wallet| {
            wallet.send_all_quote_blocking(&address, fee_rate, utxos_to_spend)
        })
        .await
    }

    /// Sends `amount_sats` to `address`, from `utxos_to_spend` exactly when given. The
    /// transaction signals replace-by-fee. `Err` means nothing was sent and no coin is held.
    pub async fn send_to_address(
        self: Arc<Self>,
        address: String,
        amount_sats: u64,
        fee_rate: OnchainFeeRate,
        utxos_to_spend: Option<Vec<OnchainOutPoint>>,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        self.call("onchain wallet send", move |wallet| {
            let build = wallet.payment_builder(&address, amount_sats, fee_rate, utxos_to_spend)?;
            wallet.send_now(build)
        })
        .await
    }

    /// Sends every spendable coin to `address`, less the fee, or every one of
    /// `utxos_to_spend`. A coin that costs more in fee at `fee_rate` than it holds stays in
    /// the wallet; with nothing worth sending the call fails with `UneconomicalOutputs`.
    pub async fn send_all_to_address(
        self: Arc<Self>,
        address: String,
        fee_rate: OnchainFeeRate,
        utxos_to_spend: Option<Vec<OnchainOutPoint>>,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        self.call("onchain wallet send all", move |wallet| {
            let build = wallet.drain_builder(&address, fee_rate, utxos_to_spend)?;
            wallet.send_now(build)
        })
        .await
    }

    /// Builds and signs a send without broadcasting it, to show its txid and fee first. Its
    /// coins are held until it is broadcast, cancelled, dropped or ten minutes old.
    pub async fn prepare_send_to_address(
        self: Arc<Self>,
        address: String,
        amount_sats: u64,
        fee_rate: OnchainFeeRate,
        utxos_to_spend: Option<Vec<OnchainOutPoint>>,
    ) -> Result<Arc<PreparedOnchainSend>, OnchainWalletError> {
        let wallet = Arc::clone(&self);
        self.call("onchain wallet prepare send", move |_| {
            let build = wallet.payment_builder(&address, amount_sats, fee_rate, utxos_to_spend)?;
            let (id, summary) = wallet.prepare(false, build)?;
            Ok(wallet.prepared_send(id, summary))
        })
        .await
    }

    /// [`Self::prepare_send_to_address`] for every spendable coin, or every one of
    /// `utxos_to_spend`. The result says how many coins were left out as not worth their fee.
    pub async fn prepare_send_all_to_address(
        self: Arc<Self>,
        address: String,
        fee_rate: OnchainFeeRate,
        utxos_to_spend: Option<Vec<OnchainOutPoint>>,
    ) -> Result<Arc<PreparedOnchainSend>, OnchainWalletError> {
        let wallet = Arc::clone(&self);
        self.call("onchain wallet prepare send all", move |_| {
            let build = wallet.drain_builder(&address, fee_rate, utxos_to_spend)?;
            let (id, summary) = wallet.prepare(false, build)?;
            Ok(wallet.prepared_send(id, summary))
        })
        .await
    }

    /// Replaces the pending transaction `txid` with one that pays `fee_rate` and the same
    /// recipients. The higher fee comes out of its change, then out of confirmed coins
    /// that are worth their own fee at that rate; what those leave becomes change, also
    /// when the original had none. A transaction whose only output is this wallet's pays
    /// the fee out of that output. The result names the replacement.
    ///
    /// Fails with `TransactionHasDescendant` when a pending transaction of this wallet
    /// spends an output of `txid`: replacing would cancel that one too.
    ///
    /// `txid` may also name a transaction `list_pending_broadcasts` lists as `Dropped`. Its
    /// replacement spends the same coins, so only one of the two can confirm.
    pub async fn bump_fee_by_rbf(
        self: Arc<Self>,
        txid: String,
        fee_rate: OnchainFeeRate,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        self.call("onchain wallet fee bump", move |wallet| {
            let build = wallet.replacement_builder(&txid, fee_rate)?;
            wallet.send_now(build)
        })
        .await
    }

    /// [`Self::bump_fee_by_rbf`] without the broadcast, to show the replacement's fee
    /// first. Until it is broadcast the original is untouched and can be bumped another
    /// way; only coins the replacement adds are held. Of several prepared for one
    /// transaction, one can be broadcast.
    pub async fn prepare_bump_fee_by_rbf(
        self: Arc<Self>,
        txid: String,
        fee_rate: OnchainFeeRate,
    ) -> Result<Arc<PreparedOnchainSend>, OnchainWalletError> {
        let wallet = Arc::clone(&self);
        self.call("onchain wallet prepare fee bump", move |_| {
            let build = wallet.replacement_builder(&txid, fee_rate)?;
            let (id, summary) = wallet.prepare(false, build)?;
            Ok(wallet.prepared_send(id, summary))
        })
        .await
    }

    /// Spends this wallet's outputs of the pending transaction `txid` in a child that pays
    /// `fee_rate`, so miners take both. Without a rate, the one
    /// `calculate_cpfp_fee_rate(txid, true, destination_address)` gives is used. The child
    /// pays to `destination_address`, or to a change address of this wallet.
    pub async fn accelerate_by_cpfp(
        self: Arc<Self>,
        txid: String,
        fee_rate: Option<OnchainFeeRate>,
        destination_address: Option<String>,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        self.call("onchain wallet cpfp", move |wallet| {
            let build = wallet.child_builder(&txid, fee_rate, destination_address.as_deref())?;
            wallet.send_now(build)
        })
        .await
    }

    /// [`Self::accelerate_by_cpfp`] without the broadcast, to show the child's fee first.
    /// The parent's outputs it spends are held.
    pub async fn prepare_accelerate_by_cpfp(
        self: Arc<Self>,
        txid: String,
        fee_rate: Option<OnchainFeeRate>,
        destination_address: Option<String>,
    ) -> Result<Arc<PreparedOnchainSend>, OnchainWalletError> {
        let wallet = Arc::clone(&self);
        self.call("onchain wallet prepare cpfp", move |_| {
            let build = wallet.child_builder(&txid, fee_rate, destination_address.as_deref())?;
            let (id, summary) = wallet.prepare(false, build)?;
            Ok(wallet.prepared_send(id, summary))
        })
        .await
    }

    /// The fee rate a child of the pending transaction `parent_txid` needs so that the
    /// package pays the server's estimate for confirmation within 2 blocks (`urgent`) or 6.
    /// The package is the child, sized for `destination_address` or a change address, the
    /// parent, and the parent's unconfirmed ancestors whose fees this wallet knows. An
    /// ancestor paid from coins the wallet does not know is not counted, so the result can
    /// be too low below an incoming payment that itself waits on a cheap parent.
    ///
    /// Fails with `TransactionFeeUnknown` when the parent's own fee is not known: pass a
    /// rate to `accelerate_by_cpfp` then.
    pub async fn calculate_cpfp_fee_rate(
        self: Arc<Self>,
        parent_txid: String,
        urgent: bool,
        destination_address: Option<String>,
    ) -> Result<OnchainFeeRate, OnchainWalletError> {
        self.call("onchain wallet cpfp fee rate", move |wallet| {
            let destination = destination_address
                .as_deref()
                .map(|address| wallet.parse_address(address))
                .transpose()?;
            wallet.cpfp_rate_blocking(parse_txid(&parent_txid)?, urgent, destination.as_ref())
        })
        .await
    }

    /// [`Self::calculate_cpfp_fee_rate`] for a rate the caller already has. No network call.
    pub async fn calculate_cpfp_fee_rate_for_target(
        self: Arc<Self>,
        parent_txid: String,
        target_fee_rate: OnchainFeeRate,
        destination_address: Option<String>,
    ) -> Result<OnchainFeeRate, OnchainWalletError> {
        self.call("onchain wallet cpfp fee rate", move |wallet| {
            let parent = parse_txid(&parent_txid)?;
            self::fee_rate(target_fee_rate)?;
            let destination = destination_address
                .as_deref()
                .map(|address| wallet.parse_address(address))
                .transpose()?;
            wallet.read_state(|state| {
                wallet.cpfp_rate_for_target(state, parent, target_fee_rate, destination.as_ref())
            })
        })
        .await
    }

    /// Hands the transaction `txid` to the server again, unchanged: a pending one, or one
    /// listed as `Dropped`, which counts as pending again from this call on. For a send
    /// whose outcome is unknown or that a server lost this is the safe retry: it cannot pay
    /// twice. A refusal here changes nothing; a sync decides what became of the transaction.
    pub async fn rebroadcast_transaction(
        self: Arc<Self>,
        txid: String,
    ) -> Result<OnchainRebroadcastResult, OnchainWalletError> {
        self.call("onchain wallet rebroadcast", move |wallet| {
            wallet.rebroadcast_blocking(parse_txid(&txid)?)
        })
        .await
    }

    /// Forgets a broadcast a sync marked `Dropped`. The wallet keeps nothing of the
    /// transaction after this, so it can no longer be sent again or replaced, and a new
    /// send to the same address is no longer made to spend one of its coins. A node that
    /// still has the transaction can still confirm it: a payment sent to the recipient
    /// after this may then come on top of it.
    ///
    /// A broadcast whose outcome is still `Unknown` two weeks after its last attempt can be
    /// dismissed too. The wallet stops counting the transaction and its coins are free
    /// again, with the same risk. Any other broadcast is refused.
    ///
    /// The earlier transactions of the same payment that this one took the place of are
    /// dismissed with it. The txid of a transaction that is no longer listed but still
    /// counts for its payment, as `DroppedBroadcastPaysAddress` can name one, is accepted.
    pub async fn dismiss_dropped_broadcast(
        self: Arc<Self>,
        txid: String,
    ) -> Result<(), OnchainWalletError> {
        self.call("onchain wallet dismiss broadcast", move |wallet| {
            wallet.dismiss_blocking(parse_txid(&txid)?)
        })
        .await
    }

    /// The transactions this wallet broadcast that are not confirmed, oldest first, with
    /// the ones a sync marked `Dropped`.
    pub async fn list_pending_broadcasts(
        self: Arc<Self>,
    ) -> Result<Vec<OnchainPendingBroadcast>, OnchainWalletError> {
        self.call("onchain wallet pending broadcasts", |wallet| {
            wallet.pending_broadcasts_blocking()
        })
        .await
    }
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

impl PreparedOnchainSend {
    fn status(&self) -> std::sync::MutexGuard<'_, PreparedStatus> {
        // The status is one value, written whole; a panic cannot leave it half set.
        lock_or_recover(&self.status, "prepared onchain send")
    }

    fn broadcast_blocking(&self) -> Result<OnchainSendResult, OnchainWalletError> {
        {
            let mut status = self.status();
            match *status {
                PreparedStatus::Ready => *status = PreparedStatus::Broadcasting,
                PreparedStatus::Broadcasting | PreparedStatus::Broadcast => {
                    return Err(OnchainWalletError::PreparedSendAlreadyBroadcast)
                }
                PreparedStatus::Cancelled => return Err(OnchainWalletError::PreparedSendCancelled),
            }
        }
        // A panic must not leave the send "broadcasting" for good.
        let outcome = catch_panic(
            || Ok(self.wallet.dispatch(self.id, false)),
            OnchainWalletError::internal,
        )
        .unwrap_or_else(|panic| {
            // Every step from the hand-over on catches its own panics, so this one came
            // before it. The store is asked all the same.
            if self.wallet.is_tracked(self.summary.txid) == Some(true) {
                return Ok(OnchainSendResult::Unknown {
                    txid: self.summary.txid.to_string(),
                    fee_sats: self.summary.mining_fee_sats,
                });
            }
            let _ = catch_panic(|| Ok::<_, ()>(self.wallet.let_go(self.id, true)), |_| ());
            Err((panic, false))
        });
        let mut status = self.status();
        match outcome {
            Ok(result) => {
                *status = PreparedStatus::Broadcast;
                Ok(result)
            }
            Err((error, still_prepared)) => {
                *status = if still_prepared {
                    PreparedStatus::Ready
                } else {
                    PreparedStatus::Cancelled
                };
                Err(error)
            }
        }
    }

    fn cancel_blocking(&self) -> Result<(), OnchainWalletError> {
        let mut status = self.status();
        match *status {
            PreparedStatus::Ready => {}
            PreparedStatus::Cancelled => return Ok(()),
            PreparedStatus::Broadcasting | PreparedStatus::Broadcast => {
                return Err(OnchainWalletError::PreparedSendAlreadyBroadcast)
            }
        }
        *status = PreparedStatus::Cancelled;
        match self.wallet.with_state(|state| {
            OnchainWallet::discard_prepared(state, self.id);
            Ok(())
        }) {
            // A stopped wallet holds nothing.
            Ok(()) | Err(OnchainWalletError::WalletStopped) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl Drop for PreparedOnchainSend {
    fn drop(&mut self) {
        // Runs on whatever thread the app's runtime frees the object on, the main thread
        // maybe: it must not wait for the state lock, and a panic here would abort the app.
        let _ = catch_panic(
            || {
                let mut status = self.status();
                if *status == PreparedStatus::Ready {
                    *status = PreparedStatus::Cancelled;
                    self.wallet.freed_sends().push(self.id);
                }
                Ok::<_, ()>(())
            },
            |_| (),
        );
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl PreparedOnchainSend {
    pub fn txid(&self) -> String {
        self.summary.txid.to_string()
    }

    /// The outputs the transaction spends.
    pub fn inputs(&self) -> Vec<OnchainOutPoint> {
        self.summary
            .inputs
            .iter()
            .map(|outpoint| OnchainOutPoint {
                txid: outpoint.txid.to_string(),
                vout: outpoint.vout,
            })
            .collect()
    }

    /// What the recipient gets: the amount asked for, or for a send of everything what is
    /// left after the fee.
    pub fn recipient_amount_sats(&self) -> u64 {
        self.summary.recipient_amount_sats
    }

    pub fn mining_fee_sats(&self) -> u64 {
        self.summary.mining_fee_sats
    }

    /// The fee rate the signed transaction pays: its fee over its weight.
    pub fn fee_rate(&self) -> OnchainFeeRate {
        self.summary.fee_rate
    }

    /// The weight of the signed transaction. Its virtual size is a quarter, rounded up.
    pub fn weight_units(&self) -> u64 {
        self.summary.weight_units
    }

    /// For a send of everything: how many coins stay in the wallet because each costs more
    /// in fee than it holds. Zero for every other send.
    pub fn left_out_inputs(&self) -> u32 {
        self.summary.left_out.count
    }

    /// The value of the coins [`Self::left_out_inputs`] counts.
    pub fn left_out_sats(&self) -> u64 {
        self.summary.left_out.sats
    }

    /// Broadcasts the transaction. After `Err(Connection)` or `Err(Timeout)` it is still
    /// prepared and can be broadcast again; after any other error it is cancelled.
    pub async fn broadcast(self: Arc<Self>) -> Result<OnchainSendResult, OnchainWalletError> {
        super::blocking("onchain wallet broadcast", move || {
            self.broadcast_blocking()
        })
        .await
    }

    /// Frees the coins. Does nothing when it is already cancelled.
    pub async fn cancel(self: Arc<Self>) -> Result<(), OnchainWalletError> {
        super::blocking("onchain wallet cancel send", move || self.cancel_blocking()).await
    }
}
