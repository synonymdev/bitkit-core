//! Sending, fee bumps and fee estimates.
//!
//! A send has two halves. Building picks coins, builds and signs the transaction, checks the
//! signed transaction against what was asked for, and holds its coins, all under the state
//! lock and without the network. Broadcasting stores the transaction before the server sees
//! it, hands it over with no lock held, and records what the server said:
//!
//! - accepted: the transaction stays, marked as taken by a server;
//! - rejected: it is taken out again and its coins are free;
//! - unknown: it stays with its coins spent until a sync settles it.
//!
//! The store never forgets a transaction that may be in the network: the row and the
//! wallets' change sets that record it commit in one SQLite transaction before the
//! broadcast, so a crash at any later point finds it again on the next open.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use bdk_chain::ChainPosition;
use bdk_wallet::error::CreateTxError;
use bdk_wallet::{KeychainKind, LocalOutput};
use bdk_wallet_aggregate::CoinSelectionAlgorithm;
use bitcoin::psbt::Psbt;
use bitcoin::{Address, Amount, FeeRate, OutPoint, ScriptBuf, Transaction, TxOut, Txid, Weight};

use super::super::electrum::{needs_reconnect, BroadcastReply, ChainSource};
use super::super::errors::OnchainWalletError;
use super::super::store::{BroadcastRow, BroadcastWrite};
use super::super::types::{
    OnchainBroadcastKind, OnchainBroadcastState, OnchainCoinSelectionAlgorithm, OnchainFeeEstimate,
    OnchainFeeRate, OnchainOutPoint, OnchainPendingBroadcast, OnchainSendResult,
    OnchainWalletAccount, OnchainWalletUtxo,
};
use super::{
    now_secs, output_total, transaction_fee, Aggregate, OnchainWallet, WalletState,
    MAX_WALLET_OUTPUT_SATS,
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
/// A coinbase output can be spent in the block 100 after its own.
const COINBASE_MATURITY: u32 = 100;
/// A pay-to-taproot key spend: 41 bytes of input and a 66 byte witness.
const MIN_SIGNED_INPUT_WEIGHT: u64 = 230;
const MAX_FEE_TARGETS: usize = 32;
/// The longest confirmation target bitcoind estimates for.
const MAX_FEE_TARGET_BLOCKS: u32 = 1008;
/// The confirmation targets behind `calculate_cpfp_fee_rate`.
const CPFP_URGENT_TARGET_BLOCKS: u16 = 2;
const CPFP_NORMAL_TARGET_BLOCKS: u16 = 6;
/// The largest dust threshold of a change output this wallet makes (P2PKH).
const MAX_CHANGE_DUST_SATS: u64 = 546;
/// A change output is at most this heavy (P2TR, 43 bytes).
const MAX_CHANGE_OUTPUT_WEIGHT: u64 = 172;

/// A transaction that was built and signed and holds its coins until it is broadcast,
/// cancelled or expired. It is in memory only: nothing of it was sent, so a restart may
/// forget it.
struct Prepared {
    tx: Arc<Transaction>,
    txid: Txid,
    kind: OnchainBroadcastKind,
    replaces: Option<Txid>,
    fee_sats: u64,
    created_at: u64,
    /// Set while a broadcast of it runs, so it neither expires nor is cancelled under it.
    dispatching: bool,
}

/// What the wallet tracks for sends, beside the BDK wallets.
pub(super) struct SendBook {
    next_id: u64,
    prepared: HashMap<u64, Prepared>,
    /// Coins held by a built transaction that the wallets do not know yet, by its id.
    reserved: HashMap<OutPoint, u64>,
    /// The stored broadcasts, as they are in the store or will be after the next write.
    broadcasts: HashMap<Txid, BroadcastRow>,
    /// Row changes a failed write left behind. They go out with the next write, in order.
    unwritten: Vec<BroadcastWrite>,
    /// Transactions a broadcast is handing to the server right now.
    in_flight: HashSet<Txid>,
}

impl SendBook {
    pub(super) fn new(rows: Vec<BroadcastRow>) -> Self {
        Self {
            next_id: 1,
            prepared: HashMap::new(),
            reserved: HashMap::new(),
            broadcasts: rows.into_iter().map(|row| (row.txid, row)).collect(),
            unwritten: Vec::new(),
            in_flight: HashSet::new(),
        }
    }

    fn release(&mut self, id: u64) {
        self.reserved.retain(|_, holder| *holder != id);
    }

    /// What a sync needs to know about each tracked transaction when it starts.
    pub(super) fn tracked(&self) -> HashMap<Txid, u32> {
        self.broadcasts
            .values()
            .map(|row| (row.txid, row.attempts))
            .collect()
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

fn tx_state(aggregate: &Aggregate, tx: &Transaction) -> TxState {
    let txid = tx.compute_txid();
    let mut pending = false;
    for wallet in aggregate.wallets().values() {
        if let Some(wallet_tx) = wallet.get_tx(txid) {
            if wallet_tx.chain_position.is_confirmed() {
                return TxState::Confirmed;
            }
            pending = true;
        }
    }
    if pending {
        return TxState::Pending;
    }
    let mut conflicted = None;
    for wallet in aggregate.wallets().values() {
        for input in &tx.input {
            for spender in wallet.tx_graph().outspends(input.previous_output) {
                if *spender == txid {
                    continue;
                }
                if let Some(other) = wallet.get_tx(*spender) {
                    let confirmed = other.chain_position.is_confirmed();
                    conflicted = Some(conflicted.unwrap_or(false) || confirmed);
                }
            }
        }
    }
    if let Some(confirmed) = conflicted {
        return TxState::Conflicted { confirmed };
    }
    let known = aggregate
        .wallets()
        .values()
        .any(|wallet| wallet.tx_graph().get_tx(txid).is_some());
    if known {
        TxState::Evicted
    } else {
        TxState::NotKnown
    }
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

/// Whether another transaction the wallets count, confirmed or not, spends an output of
/// `txid`.
fn has_counted_spender(aggregate: &Aggregate, txid: Txid, outputs: usize) -> bool {
    aggregate.wallets().values().any(|wallet| {
        (0..outputs).any(|vout| {
            wallet
                .tx_graph()
                .outspends(OutPoint::new(txid, vout as u32))
                .iter()
                .any(|spender| wallet.get_tx(*spender).is_some())
        })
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

/// The fee of `weight` units at `rate`, rounded up.
fn fee_at(rate: FeeRate, weight: u64) -> u64 {
    let fee = u128::from(rate.to_sat_per_kwu()) * u128::from(weight);
    u64::try_from(fee.div_ceil(1000)).unwrap_or(u64::MAX)
}

/// The rate `fee` pays for `weight` units, rounded down. `weight` of a transaction is never
/// zero; a zero is answered with zero.
fn rate_of(fee: u64, weight: u64) -> u64 {
    if weight == 0 {
        return 0;
    }
    u64::try_from(u128::from(fee) * 1000 / u128::from(weight)).unwrap_or(u64::MAX)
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

fn selection_algorithm(algorithm: OnchainCoinSelectionAlgorithm) -> CoinSelectionAlgorithm {
    match algorithm {
        OnchainCoinSelectionAlgorithm::BranchAndBound => CoinSelectionAlgorithm::BranchAndBound,
        OnchainCoinSelectionAlgorithm::LargestFirst => CoinSelectionAlgorithm::LargestFirst,
        OnchainCoinSelectionAlgorithm::OldestFirst => CoinSelectionAlgorithm::OldestFirst,
        OnchainCoinSelectionAlgorithm::SingleRandomDraw => CoinSelectionAlgorithm::SingleRandomDraw,
    }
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

/// What a signed transaction is checked against before it may be broadcast.
enum Expect<'a> {
    /// One payment of `amount` to `recipient`, from `chosen` exactly when given.
    Payment {
        recipient: &'a ScriptBuf,
        amount: u64,
        chosen: Option<&'a [OutPoint]>,
    },
    /// Every input's value, less the fee, to `destination`.
    Drain {
        destination: &'a ScriptBuf,
        inputs: &'a [OutPoint],
    },
    /// The same payments as `original`, for a higher fee.
    Replacement {
        original: &'a Transaction,
        original_fee: u64,
    },
}

/// [`Expect`] with owned parts, for the tests.
#[cfg(test)]
pub(in super::super) enum VerifyForTest {
    Payment {
        recipient: ScriptBuf,
        amount: u64,
        chosen: Option<Vec<OutPoint>>,
    },
    Drain {
        destination: ScriptBuf,
        inputs: Vec<OutPoint>,
    },
    Replacement {
        original: Transaction,
        original_fee: u64,
    },
}

/// A built and signed transaction that passed [`verify_built`].
struct Built {
    tx: Transaction,
    fee_sats: u64,
    /// What goes to the recipient: the amount, or for a drain what is left after the fee.
    recipient_amount_sats: u64,
    kind: OnchainBroadcastKind,
    replaces: Option<Txid>,
}

/// Checks the signed transaction against the request. BDK and the aggregate crate built it;
/// this reads the result on its own, so a bug there fails here instead of on the chain.
fn verify_built(
    aggregate: &Aggregate,
    tx: &Transaction,
    rate: FeeRate,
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
    // transaction carries the height of the one that built it.
    let tip_height = aggregate
        .wallets()
        .values()
        .map(|wallet| wallet.latest_checkpoint().height())
        .max()
        .unwrap_or(0);
    if !tx.lock_time.is_block_height() || tx.lock_time.to_consensus_u32() > tip_height {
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

    // Outputs the request names must be there once each; any other must be change of ours.
    let mut unmatched: Vec<&TxOut> = tx.output.iter().collect();
    let mut take = |script: &ScriptBuf, value: u64| -> bool {
        match unmatched
            .iter()
            .position(|output| output.script_pubkey == *script && output.value.to_sat() == value)
        {
            Some(position) => {
                unmatched.swap_remove(position);
                true
            }
            None => false,
        }
    };
    let mut may_drop_change = true;
    let mut max_change_outputs = 1;
    let mut replaced_fee = None;
    let recipient_amount = match expect {
        Expect::Payment {
            recipient,
            amount,
            chosen,
        } => {
            if !take(recipient, *amount) {
                return Err(fail("the payment output is missing or has another amount"));
            }
            if let Some(chosen) = chosen {
                let chosen: HashSet<OutPoint> = chosen.iter().copied().collect();
                if chosen != spent {
                    return Err(fail("the inputs are not the chosen outputs"));
                }
            }
            *amount
        }
        Expect::Drain {
            destination,
            inputs,
        } => {
            let inputs: HashSet<OutPoint> = inputs.iter().copied().collect();
            if inputs != spent {
                return Err(fail("the inputs are not the ones to drain"));
            }
            if tx.output.len() != 1 || tx.output[0].script_pubkey != **destination {
                return Err(fail("a drain must have one output, to its destination"));
            }
            may_drop_change = false;
            max_change_outputs = 0;
            let value = tx.output[0].value.to_sat();
            take(destination, value);
            value
        }
        Expect::Replacement {
            original,
            original_fee,
        } => {
            for input in &original.input {
                if !spent.contains(&input.previous_output) {
                    return Err(fail("the replacement does not spend an original input"));
                }
            }
            let mut paid = 0u64;
            let mut original_change = 0;
            for output in &original.output {
                if is_our_change(aggregate, &output.script_pubkey) {
                    original_change += 1;
                    continue;
                }
                if !take(&output.script_pubkey, output.value.to_sat()) {
                    return Err(fail("the replacement changes a payment"));
                }
                paid = paid.saturating_add(output.value.to_sat());
            }
            max_change_outputs = original_change.max(1);
            replaced_fee = Some(*original_fee);
            paid
        }
    };
    if unmatched.len() > max_change_outputs {
        return Err(fail("unexpected outputs"));
    }
    if unmatched
        .iter()
        .any(|output| !is_our_change(aggregate, &output.script_pubkey))
    {
        return Err(fail("an extra output is not this wallet's change"));
    }

    // The fee: no less than the rate asked for and than nodes relay, and no more than the
    // rate plus what a change output too small to make leaves to the miner.
    let vsize = weight.div_ceil(4);
    let mut floor = (u128::from(fee_at(rate, weight)) * 95 / 100) as u64;
    floor = floor.max(vsize);
    // Signatures can come out a few bytes under the size the fee was computed for.
    let padded = weight + 16 * tx.input.len() as u64 + 16;
    let mut ceiling = fee_at(rate, padded).saturating_add(2);
    if let Some(original_fee) = replaced_fee {
        // A replacement pays for its own relay on top of what it replaces.
        floor = floor.max(original_fee.saturating_add(vsize));
        ceiling = ceiling.max(
            original_fee
                .saturating_add(padded.div_ceil(4))
                .saturating_add(2),
        );
    }
    if may_drop_change {
        ceiling = ceiling
            .saturating_add(MAX_CHANGE_DUST_SATS)
            .saturating_add(fee_at(rate, MAX_CHANGE_OUTPUT_WEIGHT));
    }
    if fee < floor {
        return Err(fail("the fee is below the rate asked for"));
    }
    if fee > ceiling {
        return Err(fail("the fee is above the rate asked for"));
    }
    Ok((fee, recipient_amount))
}

fn map_create_error(error: CreateTxError) -> OnchainWalletError {
    match error {
        CreateTxError::CoinSelection(_) => OnchainWalletError::InsufficientFunds,
        CreateTxError::OutputBelowDustLimit(_) => OnchainWalletError::InsufficientFunds,
        // The other errors can print descriptors or outpoints, so only their kind is kept.
        _ => OnchainWalletError::internal("the transaction could not be built"),
    }
}

impl OnchainWallet {
    // ── Coins ───────────────────────────────────────────────────────────

    /// Drops prepared sends past their time and frees their coins.
    fn purge_expired(&self, state: &mut WalletState) {
        let ttl = self.prepared_ttl_secs.load(Ordering::Acquire);
        let now = now_secs();
        let expired: Vec<u64> = state
            .sends
            .prepared
            .iter()
            .filter(|(_, prepared)| {
                !prepared.dispatching && now.saturating_sub(prepared.created_at) >= ttl
            })
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            Self::discard_prepared(state, id);
        }
    }

    /// Forgets a prepared send: its coins are free and its change address is used again.
    fn discard_prepared(state: &mut WalletState, id: u64) {
        if let Some(prepared) = state.sends.prepared.remove(&id) {
            Self::cancel_built(state, &prepared.tx);
        }
        state.sends.release(id);
    }

    /// Lets the next transaction use the change address `tx` took.
    fn cancel_built(state: &mut WalletState, tx: &Transaction) {
        for wallet in state.aggregate.wallets_mut().values_mut() {
            wallet.cancel_tx(tx);
        }
    }

    /// The coins a send may spend, as ldk-node counts the spendable balance: confirmed and
    /// mature, plus the wallet's own unconfirmed change, plus other unconfirmed coins when
    /// the wallet was opened to count them. Coins a built transaction holds are left out.
    fn spendable_coins(&self, state: &WalletState) -> Vec<(OnchainWalletAccount, LocalOutput)> {
        let mut coins = Vec::new();
        for account in state.loaded_accounts() {
            let Some(wallet) = state.aggregate.wallet(&account) else {
                continue;
            };
            let tip_height = wallet.latest_checkpoint().height();
            for output in wallet.list_unspent() {
                if output.is_spent || state.sends.reserved.contains_key(&output.outpoint) {
                    continue;
                }
                let spendable = match &output.chain_position {
                    ChainPosition::Confirmed { anchor, .. } => {
                        let coinbase = wallet
                            .tx_graph()
                            .get_tx(output.outpoint.txid)
                            .is_some_and(|tx| tx.is_coinbase());
                        let age = tip_height.saturating_sub(anchor.block_id.height);
                        !coinbase || age.saturating_add(1) >= COINBASE_MATURITY
                    }
                    ChainPosition::Unconfirmed { .. } => {
                        output.keychain == KeychainKind::Internal
                            || self.include_untrusted_pending_in_spendable
                    }
                };
                if spendable {
                    coins.push((account, output));
                }
            }
        }
        coins
    }

    /// Every unspent output that [`Self::spendable_coins`] leaves out.
    fn unspendable_outpoints(&self, state: &WalletState) -> HashSet<OutPoint> {
        let spendable: HashSet<OutPoint> = self
            .spendable_coins(state)
            .into_iter()
            .map(|(_, output)| output.outpoint)
            .collect();
        let mut excluded: HashSet<OutPoint> = state.sends.reserved.keys().copied().collect();
        for wallet in state.aggregate.wallets().values() {
            excluded.extend(
                wallet
                    .list_unspent()
                    .map(|output| output.outpoint)
                    .filter(|outpoint| !spendable.contains(outpoint)),
            );
        }
        excluded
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

    /// Picks the coins of a payment: the chosen ones when given, else by Branch and Bound
    /// over everything spendable.
    fn payment_inputs(
        &self,
        state: &WalletState,
        recipient: &ScriptBuf,
        amount_sats: u64,
        rate: FeeRate,
        chosen: Option<&[OutPoint]>,
    ) -> Result<Vec<OutPoint>, OnchainWalletError> {
        let coins: Vec<LocalOutput> = self
            .spendable_coins(state)
            .into_iter()
            .map(|(_, output)| output)
            .collect();
        if let Some(chosen) = chosen {
            if chosen.is_empty() {
                return Err(OnchainWalletError::invalid_input(
                    "no output is chosen to spend",
                ));
            }
            let spendable: HashSet<OutPoint> = coins.iter().map(|coin| coin.outpoint).collect();
            if chosen.iter().any(|outpoint| !spendable.contains(outpoint)) {
                return Err(OnchainWalletError::UtxoNotSpendable);
            }
            return Ok(chosen.to_vec());
        }
        if coins.is_empty() {
            return Err(OnchainWalletError::InsufficientFunds);
        }
        Self::select(
            state,
            coins,
            recipient,
            amount_sats,
            rate,
            CoinSelectionAlgorithm::BranchAndBound,
        )
    }

    fn select(
        state: &WalletState,
        coins: Vec<LocalOutput>,
        recipient: &ScriptBuf,
        amount_sats: u64,
        rate: FeeRate,
        algorithm: CoinSelectionAlgorithm,
    ) -> Result<Vec<OutPoint>, OnchainWalletError> {
        use bdk_wallet_aggregate::Error;
        // Only its size and dust limit matter here; no address is taken.
        let change_script = state
            .aggregate
            .primary_wallet()
            .peek_address(KeychainKind::Internal, 0)
            .address
            .script_pubkey();
        state
            .aggregate
            .select_utxos_for_payment(
                amount_sats,
                coins,
                rate,
                algorithm,
                &change_script,
                recipient,
            )
            .map_err(|error| match error {
                Error::InsufficientFunds | Error::NoSpendableOutputs => {
                    OnchainWalletError::InsufficientFunds
                }
                other => OnchainWalletError::internal(other.to_string()),
            })
    }

    /// Builds the unsigned payment on the primary wallet, which also owns the change.
    fn payment_psbt(
        state: &mut WalletState,
        recipient: &ScriptBuf,
        amount_sats: u64,
        rate: FeeRate,
        inputs: &[OutPoint],
    ) -> Result<Psbt, OnchainWalletError> {
        let infos = state
            .aggregate
            .prepare_outpoints_for_psbt(inputs)
            .map_err(|_| OnchainWalletError::UtxoNotSpendable)?;
        let mut builder = state.aggregate.primary_wallet_mut().build_tx();
        builder
            .add_recipient(recipient.clone(), Amount::from_sat(amount_sats))
            .fee_rate(rate);
        bdk_wallet_aggregate::utxo::add_utxos_to_tx_builder(&mut builder, &infos)
            .map_err(|_| OnchainWalletError::UtxoNotSpendable)?;
        builder.manually_selected_only();
        builder.finish().map_err(map_create_error)
    }

    /// Builds an unsigned transaction that sends all of `inputs`, less the fee, to
    /// `destination`.
    fn drain_psbt(
        state: &mut WalletState,
        destination: &ScriptBuf,
        rate: FeeRate,
        inputs: &[OutPoint],
    ) -> Result<Psbt, OnchainWalletError> {
        if inputs.is_empty() {
            return Err(OnchainWalletError::NoSpendableOutputs);
        }
        // Building over thousands of inputs takes long. No signed input is lighter than
        // this, so such a transaction is refused before it is built.
        if (inputs.len() as u64).saturating_mul(MIN_SIGNED_INPUT_WEIGHT) > MAX_STANDARD_TX_WEIGHT {
            return Err(OnchainWalletError::TransactionTooLarge);
        }
        let infos = state
            .aggregate
            .prepare_outpoints_for_psbt(inputs)
            .map_err(|_| OnchainWalletError::UtxoNotSpendable)?;
        let mut builder = state.aggregate.primary_wallet_mut().build_tx();
        builder.drain_to(destination.clone()).fee_rate(rate);
        bdk_wallet_aggregate::utxo::add_utxos_to_tx_builder(&mut builder, &infos)
            .map_err(|_| OnchainWalletError::UtxoNotSpendable)?;
        builder.manually_selected_only();
        builder.finish().map_err(map_create_error)
    }

    /// Refuses a transaction that will be too heavy to relay, before its inputs are signed.
    /// The signed weight is read from the fee, which was set for it at `rate`. A change too
    /// small to make adds to the fee, so this can refuse a transaction a little under the
    /// limit, and never passes one over it.
    fn check_planned_weight(
        state: &WalletState,
        psbt: &Psbt,
        rate: FeeRate,
    ) -> Result<(), OnchainWalletError> {
        let unsigned = psbt.unsigned_tx.weight().to_wu();
        let planned = state
            .aggregate
            .calculate_fee_from_psbt(psbt)
            .ok()
            .zip(Some(rate.to_sat_per_kwu()).filter(|rate| *rate > 0))
            .map_or(0, |(fee, rate)| {
                u64::try_from(u128::from(fee) * 1000 / u128::from(rate)).unwrap_or(u64::MAX)
            });
        if unsigned.max(planned) > MAX_STANDARD_TX_WEIGHT {
            return Err(OnchainWalletError::TransactionTooLarge);
        }
        Ok(())
    }

    /// Signs and checks a built transaction. On failure its change address is given back.
    fn sign_and_verify(
        state: &mut WalletState,
        psbt: Psbt,
        rate: FeeRate,
        expect: &Expect<'_>,
        kind: OnchainBroadcastKind,
    ) -> Result<Built, OnchainWalletError> {
        let unsigned = psbt.unsigned_tx.clone();
        let signed = Self::check_planned_weight(state, &psbt, rate).and_then(|()| {
            state
                .aggregate
                .sign_psbt_all(psbt)
                .map_err(|_| OnchainWalletError::SigningFailed)
        });
        let built = signed.and_then(|tx| {
            let (fee_sats, recipient_amount_sats) =
                verify_built(&state.aggregate, &tx, rate, expect)?;
            Ok(Built {
                tx,
                fee_sats,
                recipient_amount_sats,
                kind,
                replaces: None,
            })
        });
        if built.is_err() {
            Self::cancel_built(state, &unsigned);
        }
        built
    }

    fn build_payment(
        &self,
        state: &mut WalletState,
        recipient: &ScriptBuf,
        amount_sats: u64,
        rate: FeeRate,
        chosen: Option<&[OutPoint]>,
    ) -> Result<Built, OnchainWalletError> {
        let inputs = self.payment_inputs(state, recipient, amount_sats, rate, chosen)?;
        let psbt = Self::payment_psbt(state, recipient, amount_sats, rate, &inputs)?;
        Self::sign_and_verify(
            state,
            psbt,
            rate,
            &Expect::Payment {
                recipient,
                amount: amount_sats,
                chosen,
            },
            OnchainBroadcastKind::Send,
        )
    }

    fn build_drain(
        &self,
        state: &mut WalletState,
        destination: &ScriptBuf,
        rate: FeeRate,
    ) -> Result<Built, OnchainWalletError> {
        let inputs: Vec<OutPoint> = self
            .spendable_coins(state)
            .into_iter()
            .map(|(_, output)| output.outpoint)
            .collect();
        let psbt = Self::drain_psbt(state, destination, rate, &inputs)?;
        Self::sign_and_verify(
            state,
            psbt,
            rate,
            &Expect::Drain {
                destination,
                inputs: &inputs,
            },
            OnchainBroadcastKind::SendAll,
        )
    }

    /// The fee of an unsigned transaction, which is then dropped.
    fn psbt_fee(
        state: &mut WalletState,
        psbt: Psbt,
        rate: FeeRate,
    ) -> Result<u64, OnchainWalletError> {
        let fee = state
            .aggregate
            .calculate_fee_from_psbt(&psbt)
            .map_err(|error| OnchainWalletError::internal(error.to_string()));
        Self::cancel_built(state, &psbt.unsigned_tx);
        Self::check_planned_weight(state, &psbt, rate)?;
        fee
    }

    fn send_all_fee(
        &self,
        state: &mut WalletState,
        destination: &ScriptBuf,
        rate: FeeRate,
    ) -> Result<u64, OnchainWalletError> {
        let inputs: Vec<OutPoint> = self
            .spendable_coins(state)
            .into_iter()
            .map(|(_, output)| output.outpoint)
            .collect();
        let psbt = Self::drain_psbt(state, destination, rate, &inputs)?;
        Self::psbt_fee(state, psbt, rate)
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
        if tx_state(&state.aggregate, &tx) != TxState::Pending {
            return Err(OnchainWalletError::TransactionAlreadyConfirmed);
        }
        let fee = transaction_fee(&state.aggregate, &tx)
            .ok_or_else(|| OnchainWalletError::internal("the transaction's fee is not known"))?;
        Ok((tx, fee))
    }

    fn build_replacement(
        &self,
        state: &mut WalletState,
        txid: Txid,
        rate: FeeRate,
    ) -> Result<Built, OnchainWalletError> {
        use bdk_wallet_aggregate::Error;
        let (original, original_fee) = match Self::pending_transaction(state, txid) {
            // A transaction with an input of someone else's has no fee the wallet knows.
            Err(OnchainWalletError::Internal { .. }) => {
                return Err(OnchainWalletError::TransactionNotOwned)
            }
            other => other?,
        };
        for input in &original.input {
            let ours = known_txout(&state.aggregate, input.previous_output)
                .is_some_and(|prevout| is_ours(&state.aggregate, &prevout.script_pubkey));
            if !ours {
                return Err(OnchainWalletError::TransactionNotOwned);
            }
        }
        if !original.is_explicitly_rbf() {
            return Err(OnchainWalletError::TransactionNotReplaceable);
        }
        // Replacing it would cancel whatever spends its outputs, a payment maybe.
        if has_counted_spender(&state.aggregate, txid, original.output.len()) {
            return Err(OnchainWalletError::TransactionNotReplaceable);
        }
        // As BDK and the relay rules: at least 1 sat/vB above what it pays now.
        let original_weight = original.weight().to_wu();
        let min_sat_per_kwu = rate_of(original_fee, original_weight)
            .saturating_add(MIN_FEE_RATE_SAT_PER_KWU)
            .saturating_add(1);
        if rate.to_sat_per_kwu() < min_sat_per_kwu {
            return Err(OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu });
        }
        let has_change = original
            .output
            .iter()
            .any(|output| is_our_change(&state.aggregate, &output.script_pubkey));

        let excluded = self.unspendable_outpoints(state);
        let (tx, _) = state
            .aggregate
            .build_rbf_excluding(txid, rate, &excluded)
            .map_err(|error| match error {
                Error::InsufficientFunds | Error::NoSpendableOutputs if !has_change => {
                    OnchainWalletError::NoChangeOutput
                }
                Error::InsufficientFunds | Error::NoSpendableOutputs => {
                    OnchainWalletError::InsufficientFunds
                }
                Error::InvalidFeeRate => {
                    OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu }
                }
                Error::TransactionNotFound => OnchainWalletError::TransactionNotFound,
                Error::TransactionAlreadyConfirmed => {
                    OnchainWalletError::TransactionAlreadyConfirmed
                }
                Error::OnchainTxSigningFailed => OnchainWalletError::SigningFailed,
                _ => OnchainWalletError::internal("the replacement could not be built"),
            })?;
        let verified = verify_built(
            &state.aggregate,
            &tx,
            rate,
            &Expect::Replacement {
                original: &original,
                original_fee,
            },
        );
        match verified {
            Ok((fee_sats, recipient_amount_sats)) => Ok(Built {
                tx,
                fee_sats,
                recipient_amount_sats,
                kind: OnchainBroadcastKind::FeeBump,
                replaces: Some(txid),
            }),
            Err(error) => {
                Self::cancel_built(state, &tx);
                Err(error)
            }
        }
    }

    /// The outputs of the pending transaction `parent` that a child can spend: this wallet's,
    /// unspent and not held. An incoming payment counts whether or not the wallet spends
    /// unconfirmed coins of others otherwise: speeding it up is what the caller asked for.
    fn cpfp_inputs(state: &WalletState, parent: Txid) -> Vec<LocalOutput> {
        let mut outputs = Vec::new();
        for wallet in state.aggregate.wallets().values() {
            outputs.extend(wallet.list_unspent().filter(|output| {
                output.outpoint.txid == parent
                    && !output.is_spent
                    && !state.sends.reserved.contains_key(&output.outpoint)
            }));
        }
        outputs.sort_by_key(|output| output.outpoint);
        outputs.dedup_by_key(|output| output.outpoint);
        outputs
    }

    /// What a child spending `inputs` to `destination` weighs once signed, give or take a
    /// few units.
    fn child_weight(
        state: &WalletState,
        inputs: &[LocalOutput],
        destination: &ScriptBuf,
    ) -> Result<u64, OnchainWalletError> {
        let infos = state
            .aggregate
            .prepare_utxos_for_psbt(inputs)
            .map_err(|_| OnchainWalletError::UtxoNotSpendable)?;
        let output = TxOut {
            value: Amount::ZERO,
            script_pubkey: destination.clone(),
        };
        // Version, lock time, the two counts and the segwit marker, then the output.
        let mut weight = Weight::from_wu(42) + output.weight();
        for info in &infos {
            weight = weight + bitcoin::TxIn::default().segwit_weight() + info.weight;
        }
        Ok(weight.to_wu())
    }

    fn cpfp_destination(
        &self,
        state: &mut WalletState,
        destination: Option<&ScriptBuf>,
    ) -> ScriptBuf {
        match destination {
            Some(destination) => destination.clone(),
            None => {
                // Marked used so two children built at once get two addresses; cancelling
                // the child unmarks it.
                let wallet = state.aggregate.primary_wallet_mut();
                let info = wallet.next_unused_address(KeychainKind::Internal);
                wallet.mark_used(KeychainKind::Internal, info.index);
                info.address.script_pubkey()
            }
        }
    }

    fn build_child(
        &self,
        state: &mut WalletState,
        parent: Txid,
        rate: FeeRate,
        destination: Option<&ScriptBuf>,
    ) -> Result<Built, OnchainWalletError> {
        Self::pending_transaction(state, parent)
            .map(|_| ())
            .or_else(|error| match error {
                // The child needs the parent pending, not its fee.
                OnchainWalletError::Internal { .. } => Ok(()),
                other => Err(other),
            })?;
        let inputs = Self::cpfp_inputs(state, parent);
        if inputs.is_empty() {
            return Err(OnchainWalletError::NoSpendableOutputs);
        }
        let outpoints: Vec<OutPoint> = inputs.iter().map(|output| output.outpoint).collect();
        let destination = self.cpfp_destination(state, destination);
        let psbt = match Self::drain_psbt(state, &destination, rate, &outpoints) {
            Ok(psbt) => psbt,
            Err(error) => {
                Self::unmark_change(state, &destination);
                return Err(error);
            }
        };
        Self::sign_and_verify(
            state,
            psbt,
            rate,
            &Expect::Drain {
                destination: &destination,
                inputs: &outpoints,
            },
            OnchainBroadcastKind::Cpfp,
        )
    }

    /// Gives back a change address that was taken for a transaction that was not built.
    fn unmark_change(state: &mut WalletState, script: &ScriptBuf) {
        for wallet in state.aggregate.wallets_mut().values_mut() {
            if let Some((keychain, index)) = wallet.derivation_of_spk(script.clone()) {
                wallet.unmark_used(keychain, index);
            }
        }
    }

    /// The child rate that brings `parent` and its child to `target` together.
    fn cpfp_rate_for_target(
        &self,
        state: &WalletState,
        parent: Txid,
        target: OnchainFeeRate,
    ) -> Result<OnchainFeeRate, OnchainWalletError> {
        let (parent_tx, parent_fee) = Self::pending_transaction(state, parent)?;
        let inputs = Self::cpfp_inputs(state, parent);
        if inputs.is_empty() {
            return Err(OnchainWalletError::NoSpendableOutputs);
        }
        let destination = state
            .aggregate
            .primary_wallet()
            .peek_address(KeychainKind::Internal, 0)
            .address
            .script_pubkey();
        let child_weight = Self::child_weight(state, &inputs, &destination)?;
        let sat_per_kwu = cpfp_child_rate(
            parent_fee,
            parent_tx.weight().to_wu(),
            child_weight,
            target.sat_per_kwu,
        )
        .max(MIN_FEE_RATE_SAT_PER_KWU);
        if sat_per_kwu > MAX_FEE_RATE_SAT_PER_KWU {
            return Err(OnchainWalletError::FeeRateTooHigh {
                max_sat_per_kwu: MAX_FEE_RATE_SAT_PER_KWU,
            });
        }
        Ok(OnchainFeeRate { sat_per_kwu })
    }

    // ── Holding coins ───────────────────────────────────────────────────

    /// Holds the inputs of a built transaction, so no other send picks them, and keeps the
    /// transaction until it is broadcast, cancelled or expired.
    fn hold(
        state: &mut WalletState,
        built: Built,
        one_shot: bool,
    ) -> Result<(u64, PreparedSummary), OnchainWalletError> {
        let inputs: Vec<OutPoint> = built
            .tx
            .input
            .iter()
            .map(|input| input.previous_output)
            .collect();
        // Selection never offers a held coin. A second fee bump of one transaction would
        // spend the same inputs as the first, and is refused here.
        if inputs
            .iter()
            .any(|outpoint| state.sends.reserved.contains_key(outpoint))
        {
            Self::cancel_built(state, &built.tx);
            return Err(OnchainWalletError::UtxoNotSpendable);
        }
        let id = state.sends.next_id;
        state.sends.next_id += 1;
        for outpoint in &inputs {
            state.sends.reserved.insert(*outpoint, id);
        }
        let txid = built.tx.compute_txid();
        let summary = PreparedSummary {
            txid,
            inputs,
            recipient_amount_sats: built.recipient_amount_sats,
            mining_fee_sats: built.fee_sats,
        };
        state.sends.prepared.insert(
            id,
            Prepared {
                tx: Arc::new(built.tx),
                txid,
                kind: built.kind,
                replaces: built.replaces,
                fee_sats: built.fee_sats,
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
        build: impl FnOnce(&Self, &mut WalletState) -> Result<Built, OnchainWalletError>,
    ) -> Result<(u64, PreparedSummary), OnchainWalletError> {
        self.with_state(|state| {
            self.purge_expired(state);
            let built = build(self, state)?;
            Self::hold(state, built, one_shot)
        })
    }

    // ── Broadcasting ────────────────────────────────────────────────────

    /// Writes what the wallets have staged and `writes` in one store transaction. The rows in
    /// memory change first: memory is what the wallet acts on, and a write that fails is
    /// repeated with the next one.
    pub(super) fn commit(
        state: &mut WalletState,
        writes: Vec<BroadcastWrite>,
    ) -> Result<(), OnchainWalletError> {
        for write in &writes {
            match write {
                BroadcastWrite::Put(row) => {
                    state.sends.broadcasts.insert(row.txid, row.clone());
                }
                BroadcastWrite::Delete(txid) => {
                    state.sends.broadcasts.remove(txid);
                }
            }
        }
        state.sends.unwritten.extend(writes);

        let mut changesets = Vec::new();
        for (account, wallet) in state.aggregate.wallets() {
            if let Some(staged) = wallet.staged() {
                let account_id = state
                    .aggregate
                    .persisters()
                    .get(account)
                    .ok_or(OnchainWalletError::AccountNotRegistered)?
                    .account_id();
                changesets.push((account_id, staged.clone()));
            }
        }
        if changesets.is_empty() && state.sends.unwritten.is_empty() {
            return Ok(());
        }
        state
            .store
            .write_batch(&changesets, &state.sends.unwritten)?;
        // Only now are the change sets stored, so only now may the wallets forget them.
        for wallet in state.aggregate.wallets_mut().values_mut() {
            wallet.take_staged();
        }
        state.sends.unwritten.clear();
        Ok(())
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

    /// Checks that a held transaction can still be sent: its coins are still held for it
    /// and still unspent, or spent only by the transaction it replaces.
    fn check_sendable(
        state: &WalletState,
        id: u64,
        prepared: &Prepared,
    ) -> Result<(), OnchainWalletError> {
        let replaced = match prepared.replaces {
            Some(replaces) => {
                let original = state
                    .aggregate
                    .find_tx(replaces)
                    .filter(|original| tx_state(&state.aggregate, original) == TxState::Pending)
                    .ok_or(OnchainWalletError::InputsAlreadySpent)?;
                if has_counted_spender(&state.aggregate, replaces, original.output.len()) {
                    return Err(OnchainWalletError::TransactionNotReplaceable);
                }
                original
                    .input
                    .iter()
                    .map(|input| input.previous_output)
                    .collect::<HashSet<OutPoint>>()
            }
            None => HashSet::new(),
        };
        for input in &prepared.tx.input {
            let outpoint = input.previous_output;
            if state.sends.reserved.get(&outpoint) != Some(&id) {
                return Err(OnchainWalletError::InputsAlreadySpent);
            }
            let unspent = state
                .aggregate
                .wallets()
                .values()
                .any(|wallet| wallet.get_utxo(outpoint).is_some_and(|utxo| !utxo.is_spent));
            if !unspent && !replaced.contains(&outpoint) {
                return Err(OnchainWalletError::InputsAlreadySpent);
            }
        }
        Ok(())
    }

    /// Step one of a broadcast, under the state lock: puts the transaction into the wallets
    /// and stores it with its row. After this the store knows the transaction whatever
    /// happens next. Returns its "last seen" time.
    fn record_before_broadcast(
        &self,
        id: u64,
    ) -> Result<(Arc<Transaction>, Option<Txid>, u64), OnchainWalletError> {
        self.with_state(|state| {
            let prepared = state
                .sends
                .prepared
                .remove(&id)
                .ok_or(OnchainWalletError::PreparedSendExpired)?;
            let recorded = Self::record(state, id, &prepared);
            // Recorded, its coins are spent in the wallets; refused, they are free again.
            state.sends.release(id);
            if recorded.is_err() {
                Self::cancel_built(state, &prepared.tx);
            }
            let last_seen = recorded?;
            state.sends.in_flight.insert(prepared.txid);
            Ok((Arc::clone(&prepared.tx), prepared.replaces, last_seen))
        })
    }

    fn record(
        state: &mut WalletState,
        id: u64,
        prepared: &Prepared,
    ) -> Result<u64, OnchainWalletError> {
        Self::check_sendable(state, id, prepared)?;
        // A row means this very transaction was handed to a server before. Its coins are
        // spent by it then, so it cannot be built again; a refusal of this copy would not
        // say the first one is gone.
        if state.sends.broadcasts.contains_key(&prepared.txid) {
            return Err(OnchainWalletError::InputsAlreadySpent);
        }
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

        let now = now_secs();
        let last_seen = Self::last_seen_for(&state.aggregate, &prepared.tx, now);
        for wallet in state.aggregate.wallets_mut().values_mut() {
            wallet.apply_unconfirmed_txs([(Arc::clone(&prepared.tx), last_seen)]);
        }
        let row = BroadcastRow {
            txid: prepared.txid,
            tx: Arc::clone(&prepared.tx),
            state: OnchainBroadcastState::Unknown,
            kind: prepared.kind,
            replaces: prepared.replaces,
            fee_sats: prepared.fee_sats,
            created_at: now,
            last_attempt_at: now,
            attempts: 1,
        };
        let stored = if tx_state(&state.aggregate, &prepared.tx) == TxState::Pending {
            Self::commit(state, vec![BroadcastWrite::Put(row)])
        } else {
            // A confirmed transaction spends one of the inputs.
            Err(OnchainWalletError::InputsAlreadySpent)
        };
        if let Err(error) = stored {
            // Nothing was sent, so the transaction is taken out again. What is staged goes
            // out with the next write and stores it as dropped.
            Self::evict(state, prepared.txid, last_seen);
            state.sends.broadcasts.remove(&prepared.txid);
            state
                .sends
                .unwritten
                .push(BroadcastWrite::Delete(prepared.txid));
            return Err(error);
        }
        Ok(last_seen)
    }

    fn evict(state: &mut WalletState, txid: Txid, last_seen: u64) {
        let at = last_seen.max(now_secs());
        for wallet in state.aggregate.wallets_mut().values_mut() {
            wallet.apply_evicted_txs([(txid, at)]);
        }
    }

    /// Step three of a broadcast, under the state lock again: records what the server said.
    /// The answer is returned even when recording fails or the wallet was stopped meanwhile:
    /// the stored row then still says "unknown", and the next sync settles it.
    fn record_after_broadcast(
        &self,
        tx: &Transaction,
        replaces: Option<Txid>,
        last_seen: u64,
        reply: BroadcastReply,
    ) -> OnchainSendResult {
        let txid = tx.compute_txid();
        let result = match reply {
            BroadcastReply::Accepted => OnchainSendResult::Accepted {
                txid: txid.to_string(),
            },
            BroadcastReply::Rejected(reason) => OnchainSendResult::Rejected {
                txid: txid.to_string(),
                reason,
            },
            BroadcastReply::Unknown => OnchainSendResult::Unknown {
                txid: txid.to_string(),
            },
        };
        let recorded = self.with_state(|state| {
            state.sends.in_flight.remove(&txid);
            let Some(mut row) = state.sends.broadcasts.get(&txid).cloned() else {
                return Ok(());
            };
            let writes = match reply {
                BroadcastReply::Accepted => {
                    // A sync that ran meanwhile may have put the replaced transaction back
                    // in front; the server now has this one.
                    let seen = Self::last_seen_for(&state.aggregate, tx, now_secs());
                    for wallet in state.aggregate.wallets_mut().values_mut() {
                        wallet.apply_unconfirmed_txs([(Arc::new(tx.clone()), seen)]);
                    }
                    row.state = OnchainBroadcastState::Accepted;
                    let mut writes = vec![BroadcastWrite::Put(row)];
                    if let Some(replaced) = replaces {
                        if state.sends.broadcasts.contains_key(&replaced) {
                            writes.push(BroadcastWrite::Delete(replaced));
                        }
                    }
                    writes
                }
                BroadcastReply::Rejected(_) => {
                    Self::evict(state, txid, last_seen);
                    vec![BroadcastWrite::Delete(txid)]
                }
                BroadcastReply::Unknown => Vec::new(),
            };
            Self::commit(state, writes)
        });
        if let Err(error) = recorded {
            log::warn!("onchain wallet: a broadcast's outcome was not stored");
            log::debug!("onchain wallet: outcome not stored: {error}");
        }
        result
    }

    /// A connection that answers, or the error of the server that does not. The transaction
    /// is not stored before this passed, so an unreachable server leaves nothing behind.
    fn live_source(&self) -> Result<(Arc<dyn ChainSource>, u64), OnchainWalletError> {
        let superseded = |error| match error {
            OnchainWalletError::SyncSuperseded => OnchainWalletError::Connection {
                reason: "the Electrum server changed while connecting".into(),
            },
            other => other,
        };
        let (source, generation) = self.chain_source().map_err(superseded)?;
        match source.ping() {
            Ok(()) => Ok((source, generation)),
            Err(error) => {
                if !needs_reconnect(&error) {
                    return Err(error);
                }
                // The kept connection died, as one does while the app is in the background.
                self.drop_chain_source(generation);
                let (source, generation) = self.chain_source().map_err(superseded)?;
                match source.ping() {
                    Ok(()) => Ok((source, generation)),
                    Err(error) => {
                        self.drop_chain_source(generation);
                        Err(error)
                    }
                }
            }
        }
    }

    /// Hands `tx` to the server with no lock held. A panic below counts as no answer.
    fn hand_over(
        &self,
        source: &Arc<dyn ChainSource>,
        generation: u64,
        tx: &Transaction,
    ) -> BroadcastReply {
        let reply = catch_panic(|| Ok::<_, ()>(source.broadcast(tx)), |_| ())
            .unwrap_or(BroadcastReply::Unknown);
        if reply == BroadcastReply::Unknown {
            // The connection may be the reason; the next call opens a new one.
            self.drop_chain_source(generation);
        }
        reply
    }

    /// Broadcasts the prepared send `id`. `Err` means nothing was handed to a server; the
    /// flag with it says whether the send is still prepared and can be tried again.
    fn dispatch(
        &self,
        id: u64,
        one_shot: bool,
    ) -> Result<OnchainSendResult, (OnchainWalletError, bool)> {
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

        let (source, generation) = match self.live_source() {
            Ok(live) => live,
            Err(error) => {
                let kept = self
                    .with_state(|state| {
                        if one_shot {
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
                    .unwrap_or(false);
                return Err((error, kept));
            }
        };

        let (tx, replaces, last_seen) = self
            .record_before_broadcast(id)
            .map_err(|error| (error, false))?;
        let reply = self.hand_over(&source, generation, &tx);
        Ok(self.record_after_broadcast(&tx, replaces, last_seen, reply))
    }

    fn send_now(
        &self,
        build: impl FnOnce(&Self, &mut WalletState) -> Result<Built, OnchainWalletError>,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        let (id, _) = self.prepare(true, build)?;
        self.dispatch(id, true).map_err(|(error, _)| error)
    }

    fn rebroadcast_blocking(&self, txid: Txid) -> Result<OnchainSendResult, OnchainWalletError> {
        let tx = self.read_state(|state| {
            let tx = match state.sends.broadcasts.get(&txid) {
                Some(row) => row.tx.as_ref().clone(),
                None => state
                    .aggregate
                    .find_tx(txid)
                    .ok_or(OnchainWalletError::TransactionNotFound)?,
            };
            match tx_state(&state.aggregate, &tx) {
                TxState::Pending => Ok(tx),
                TxState::Confirmed => Err(OnchainWalletError::TransactionAlreadyConfirmed),
                TxState::Conflicted { .. } => Err(OnchainWalletError::InputsAlreadySpent),
                TxState::Evicted | TxState::NotKnown => {
                    Err(OnchainWalletError::TransactionNotFound)
                }
            }
        })?;
        let (source, generation) = self.live_source()?;
        // Counted before the server sees it, so a sync that started earlier does not drop
        // the transaction on what the server said before this attempt.
        self.with_state(|state| {
            let Some(mut row) = state.sends.broadcasts.get(&txid).cloned() else {
                return Ok(());
            };
            row.attempts = row.attempts.saturating_add(1);
            row.last_attempt_at = now_secs();
            state.sends.in_flight.insert(txid);
            Self::commit(state, vec![BroadcastWrite::Put(row)]).inspect_err(|_| {
                state.sends.in_flight.remove(&txid);
            })
        })?;
        let reply = self.hand_over(&source, generation, &tx);
        let recorded = self.with_state(|state| {
            state.sends.in_flight.remove(&txid);
            let Some(mut row) = state.sends.broadcasts.get(&txid).cloned() else {
                return Ok(());
            };
            // A refusal of a transaction sent before does not say it is not in the network:
            // it may have confirmed and been spent. Only a sync settles that.
            if reply == BroadcastReply::Accepted && row.state != OnchainBroadcastState::Accepted {
                row.state = OnchainBroadcastState::Accepted;
                return Self::commit(state, vec![BroadcastWrite::Put(row)]);
            }
            Ok(())
        });
        if let Err(error) = recorded {
            log::warn!("onchain wallet: a rebroadcast's outcome was not stored");
            log::debug!("onchain wallet: outcome not stored: {error}");
        }
        let txid = txid.to_string();
        Ok(match reply {
            BroadcastReply::Accepted => OnchainSendResult::Accepted { txid },
            BroadcastReply::Rejected(reason) => OnchainSendResult::Rejected { txid, reason },
            BroadcastReply::Unknown => OnchainSendResult::Unknown { txid },
        })
    }

    // ── Settling broadcasts in a sync ───────────────────────────────────

    /// Whether a sync may drop `txid` from the mempool view because the server's history
    /// lacks it. For a transaction this wallet broadcast that takes more: the server must
    /// also say it does not have the transaction, no broadcast of it may have started since
    /// the sync did, and the last one must be a while ago. Otherwise a server whose index is
    /// behind would free coins of a payment that is on its way.
    pub(super) fn may_evict(
        &self,
        state: &WalletState,
        txid: Txid,
        planned: &HashMap<Txid, u32>,
        known_to_server: &HashMap<Txid, Option<bool>>,
    ) -> bool {
        let Some(row) = state.sends.broadcasts.get(&txid) else {
            return true;
        };
        if state.sends.in_flight.contains(&txid) {
            return false;
        }
        if planned.get(&txid) != Some(&row.attempts) {
            return false;
        }
        let grace = self.eviction_grace_secs.load(Ordering::Acquire);
        if now_secs().saturating_sub(row.last_attempt_at) < grace {
            return false;
        }
        known_to_server.get(&txid) == Some(&Some(false))
    }

    /// Brings the stored broadcasts in line with the wallets after a sync: drops the rows of
    /// transactions that confirmed, lost to a confirmed conflict or were dropped, and marks
    /// those the server reported as taken. `observed` are the transactions the sync's
    /// updates listed.
    pub(super) fn settle_broadcasts(
        state: &mut WalletState,
        observed: &HashSet<Txid>,
    ) -> Result<(), OnchainWalletError> {
        let mut writes = Vec::new();
        for row in state.sends.broadcasts.values() {
            if state.sends.in_flight.contains(&row.txid) {
                continue;
            }
            match tx_state(&state.aggregate, &row.tx) {
                TxState::Confirmed | TxState::Evicted | TxState::Conflicted { confirmed: true } => {
                    writes.push(BroadcastWrite::Delete(row.txid));
                }
                TxState::Pending => {
                    if row.state == OnchainBroadcastState::Unknown && observed.contains(&row.txid) {
                        let mut row = row.clone();
                        row.state = OnchainBroadcastState::Accepted;
                        writes.push(BroadcastWrite::Put(row));
                    }
                }
                // Displaced by a pending transaction. Dropped from the mempool as well, it is
                // settled: the server kept the other one. Otherwise the other may still lose.
                TxState::Conflicted { confirmed: false } => {
                    if was_evicted(&state.aggregate, row.txid) {
                        writes.push(BroadcastWrite::Delete(row.txid));
                    }
                }
                // Of an account that is not loaded now.
                TxState::NotKnown => {}
            }
        }
        Self::commit(state, writes)
    }

    // ── Blocking bodies of the exported calls ───────────────────────────

    fn list_spendable_blocking(&self) -> Result<Vec<OnchainWalletUtxo>, OnchainWalletError> {
        self.read_state(|state| {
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
        self.read_state(|state| {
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
            let selected = Self::select(
                state,
                coins.iter().map(|(_, coin)| coin.clone()).collect(),
                &recipient,
                target_amount_sats,
                rate,
                selection_algorithm(algorithm),
            )?;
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
                .payment_inputs(state, &recipient, amount_sats, rate, chosen.as_deref())
                .and_then(|inputs| {
                    Self::payment_psbt(state, &recipient, amount_sats, rate, &inputs)
                })
                .and_then(|psbt| Self::psbt_fee(state, psbt, rate));
            match fee {
                // As ldk-node: an amount the balance covers but not with its fee on top is
                // a "send everything", and costs what that costs.
                Err(OnchainWalletError::InsufficientFunds) if chosen.is_none() => {
                    let spendable: u64 = self
                        .spendable_coins(state)
                        .iter()
                        .map(|(_, coin)| coin.txout.value.to_sat())
                        .fold(0, u64::saturating_add);
                    if amount_sats > spendable {
                        return Err(OnchainWalletError::InsufficientFunds);
                    }
                    self.send_all_fee(state, &recipient, rate)
                }
                other => other,
            }
        })
    }

    fn send_all_fee_blocking(
        &self,
        address: &str,
        rate: OnchainFeeRate,
    ) -> Result<u64, OnchainWalletError> {
        let destination = self.parse_address(address)?;
        let rate = fee_rate(rate)?;
        self.with_state(|state| {
            self.purge_expired(state);
            self.send_all_fee(state, &destination, rate)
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
        impl FnOnce(&Self, &mut WalletState) -> Result<Built, OnchainWalletError>,
        OnchainWalletError,
    > {
        let recipient = self.parse_address(address)?;
        Self::check_amount(&recipient, amount_sats)?;
        let rate = fee_rate(rate)?;
        let chosen = utxos.as_deref().map(parse_outpoints).transpose()?;
        Ok(move |wallet: &Self, state: &mut WalletState| {
            wallet.build_payment(state, &recipient, amount_sats, rate, chosen.as_deref())
        })
    }

    fn drain_builder(
        &self,
        address: &str,
        rate: OnchainFeeRate,
    ) -> Result<
        impl FnOnce(&Self, &mut WalletState) -> Result<Built, OnchainWalletError>,
        OnchainWalletError,
    > {
        let destination = self.parse_address(address)?;
        let rate = fee_rate(rate)?;
        Ok(move |wallet: &Self, state: &mut WalletState| {
            wallet.build_drain(state, &destination, rate)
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
    ) -> Result<OnchainFeeRate, OnchainWalletError> {
        // Checked before the server is asked, so a wrong txid fails without the network.
        self.read_state(|state| {
            Self::pending_transaction(state, parent)?;
            if Self::cpfp_inputs(state, parent).is_empty() {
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
        self.read_state(|state| self.cpfp_rate_for_target(state, parent, target))
    }

    fn pending_broadcasts_blocking(
        &self,
    ) -> Result<Vec<OnchainPendingBroadcast>, OnchainWalletError> {
        self.read_state(|state| {
            let mut rows: Vec<&BroadcastRow> = state.sends.broadcasts.values().collect();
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

    /// Runs the check every signed transaction passes before it is broadcast.
    #[cfg(test)]
    pub(in super::super) fn verify_for_test(
        &self,
        tx: &Transaction,
        rate: OnchainFeeRate,
        check: &VerifyForTest,
    ) -> Result<(u64, u64), OnchainWalletError> {
        let rate = fee_rate(rate)?;
        let expect = match check {
            VerifyForTest::Payment {
                recipient,
                amount,
                chosen,
            } => Expect::Payment {
                recipient,
                amount: *amount,
                chosen: chosen.as_deref(),
            },
            VerifyForTest::Drain {
                destination,
                inputs,
            } => Expect::Drain {
                destination,
                inputs,
            },
            VerifyForTest::Replacement {
                original,
                original_fee,
            } => Expect::Replacement {
                original,
                original_fee: *original_fee,
            },
        };
        self.read_state(|state| verify_built(&state.aggregate, tx, rate, &expect))
    }

    /// Held coins and prepared sends, for tests that check nothing leaks.
    #[cfg(test)]
    pub(in super::super) fn held_for_test(&self) -> (usize, usize) {
        let guard = self.lock_state().unwrap();
        let sends = &guard.as_ref().unwrap().sends;
        (sends.reserved.len(), sends.prepared.len())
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

    /// The fee of sending every spendable coin to `address`.
    pub async fn calculate_send_all_fee(
        self: Arc<Self>,
        address: String,
        fee_rate: OnchainFeeRate,
    ) -> Result<u64, OnchainWalletError> {
        self.call("onchain wallet send all fee", move |wallet| {
            wallet.send_all_fee_blocking(&address, fee_rate)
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

    /// Sends every spendable coin to `address`, less the fee.
    pub async fn send_all_to_address(
        self: Arc<Self>,
        address: String,
        fee_rate: OnchainFeeRate,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        self.call("onchain wallet send all", move |wallet| {
            let build = wallet.drain_builder(&address, fee_rate)?;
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

    /// [`Self::prepare_send_to_address`] for every spendable coin.
    pub async fn prepare_send_all_to_address(
        self: Arc<Self>,
        address: String,
        fee_rate: OnchainFeeRate,
    ) -> Result<Arc<PreparedOnchainSend>, OnchainWalletError> {
        let wallet = Arc::clone(&self);
        self.call("onchain wallet prepare send all", move |_| {
            let build = wallet.drain_builder(&address, fee_rate)?;
            let (id, summary) = wallet.prepare(false, build)?;
            Ok(wallet.prepared_send(id, summary))
        })
        .await
    }

    /// Replaces the pending transaction `txid` with one that pays `fee_rate` and the same
    /// recipients. The higher fee comes out of its change, then out of other confirmed coins.
    /// The result names the replacement.
    pub async fn bump_fee_by_rbf(
        self: Arc<Self>,
        txid: String,
        fee_rate: OnchainFeeRate,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        self.call("onchain wallet fee bump", move |wallet| {
            let txid = parse_txid(&txid)?;
            let rate = self::fee_rate(fee_rate)?;
            wallet.send_now(move |wallet: &Self, state: &mut WalletState| {
                wallet.build_replacement(state, txid, rate)
            })
        })
        .await
    }

    /// Spends this wallet's outputs of the pending transaction `txid` in a child that pays
    /// `fee_rate`, so miners take both. Without a rate, the one
    /// `calculate_cpfp_fee_rate(txid, true)` gives is used. The child pays to
    /// `destination_address`, or to a change address of this wallet.
    pub async fn accelerate_by_cpfp(
        self: Arc<Self>,
        txid: String,
        fee_rate: Option<OnchainFeeRate>,
        destination_address: Option<String>,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        self.call("onchain wallet cpfp", move |wallet| {
            let parent = parse_txid(&txid)?;
            let destination = destination_address
                .as_deref()
                .map(|address| wallet.parse_address(address))
                .transpose()?;
            let rate = match fee_rate {
                Some(rate) => rate,
                None => wallet.cpfp_rate_blocking(parent, true)?,
            };
            let rate = self::fee_rate(rate)?;
            wallet.send_now(move |wallet: &Self, state: &mut WalletState| {
                wallet.build_child(state, parent, rate, destination.as_ref())
            })
        })
        .await
    }

    /// The fee rate a child of the pending transaction `parent_txid` needs so that both
    /// together pay the server's estimate for confirmation within 2 blocks (`urgent`) or 6.
    pub async fn calculate_cpfp_fee_rate(
        self: Arc<Self>,
        parent_txid: String,
        urgent: bool,
    ) -> Result<OnchainFeeRate, OnchainWalletError> {
        self.call("onchain wallet cpfp fee rate", move |wallet| {
            wallet.cpfp_rate_blocking(parse_txid(&parent_txid)?, urgent)
        })
        .await
    }

    /// [`Self::calculate_cpfp_fee_rate`] for a rate the caller already has. No network call.
    pub async fn calculate_cpfp_fee_rate_for_target(
        self: Arc<Self>,
        parent_txid: String,
        target_fee_rate: OnchainFeeRate,
    ) -> Result<OnchainFeeRate, OnchainWalletError> {
        self.call("onchain wallet cpfp fee rate", move |wallet| {
            let parent = parse_txid(&parent_txid)?;
            self::fee_rate(target_fee_rate)?;
            wallet.read_state(|state| wallet.cpfp_rate_for_target(state, parent, target_fee_rate))
        })
        .await
    }

    /// Hands the pending transaction `txid` to the server again, unchanged. For a send whose
    /// outcome is unknown this is the safe retry: it cannot pay twice. A refusal here
    /// changes nothing; a sync decides what became of the transaction.
    pub async fn rebroadcast_transaction(
        self: Arc<Self>,
        txid: String,
    ) -> Result<OnchainSendResult, OnchainWalletError> {
        self.call("onchain wallet rebroadcast", move |wallet| {
            wallet.rebroadcast_blocking(parse_txid(&txid)?)
        })
        .await
    }

    /// The transactions this wallet broadcast that are not confirmed, oldest first.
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
        let outcome = self.wallet.dispatch(self.id, false);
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
        // Runs on whatever thread the app's runtime frees the object on; a panic here
        // would abort the app.
        let _ = catch_panic(|| self.cancel_blocking(), OnchainWalletError::internal);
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
