//! Events: what changed in the wallet's list of transactions.
//!
//! They are found by comparing the list as the app sees it with the list as it stood at
//! the last write that succeeded, inside [`OnchainWallet::commit`], and are stored in that
//! write's transaction. So a transaction over several accounts is one event, a change
//! whose write failed gives its events with the write that stores it, and nothing keeps
//! count of what was reported beside the list itself.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bdk_chain::{BlockId, ChainPosition, ConfirmationBlockTime};
use bitcoin::address::AddressType;
use bitcoin::{Address, OutPoint, Transaction, Txid};

use super::super::errors::OnchainWalletError;
use super::super::store::SideWrite;
use super::super::types::{
    OnchainEventTransaction, OnchainFeeRate, OnchainWalletEvent, OnchainWalletEventKind,
};
use super::{now_secs, transaction_fee, OnchainWallet, WalletState};
use crate::modules::activity::{TxInput, TxOutput};

/// The most events one read returns.
const MAX_EVENTS_PER_READ: u32 = 1_000;

/// A transaction of the wallet's list.
pub(super) struct Listed {
    pub tx: Arc<Transaction>,
    /// The block it is in, when every account that has it agrees on the block.
    pub block: Option<ConfirmationBlockTime>,
    pub first_seen: Option<u64>,
    pub last_seen: Option<u64>,
    /// Every account that lists it has a finished full scan waiting to be stored.
    scanned: bool,
}

/// The list as events have told it: each transaction with the block it was confirmed in.
pub(super) type Reported = HashMap<Txid, (Arc<Transaction>, Option<BlockId>)>;

/// The wallet's list of transactions: the ones of the accounts the app sees. A transaction
/// between two accounts is in both wallets and listed once.
pub(super) fn listed(state: &WalletState) -> HashMap<Txid, Listed> {
    let mut by_txid: HashMap<Txid, Listed> = HashMap::new();
    for (account, wallet) in state.aggregate.wallets() {
        if !state.shown(account) {
            continue;
        }
        let scanned = state
            .aggregate
            .persisters()
            .get(account)
            .is_some_and(|persister| {
                persister.queued().iter().any(|write| {
                    matches!(
                        write,
                        SideWrite::Synced {
                            full_scan: true,
                            ..
                        }
                    )
                })
            });
        for wallet_tx in wallet.transactions() {
            let (block, first_seen, last_seen) = match wallet_tx.chain_position {
                ChainPosition::Confirmed { anchor, .. } => (Some(anchor), None, None),
                ChainPosition::Unconfirmed {
                    first_seen,
                    last_seen,
                } => (None, first_seen, last_seen),
            };
            match by_txid.entry(wallet_tx.tx_node.txid) {
                Entry::Vacant(entry) => {
                    entry.insert(Listed {
                        tx: Arc::clone(&wallet_tx.tx_node.tx),
                        block,
                        first_seen,
                        last_seen,
                        scanned,
                    });
                }
                Entry::Occupied(mut entry) => {
                    let known = entry.get_mut();
                    let block_id = |anchor: ConfirmationBlockTime| anchor.block_id;
                    if known.block.map(block_id) != block.map(block_id) {
                        known.block = None;
                    }
                    known.first_seen = match (known.first_seen, first_seen) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                    known.last_seen = known.last_seen.max(last_seen);
                    known.scanned &= scanned;
                }
            }
        }
    }
    by_txid
}

/// Received minus sent over the accounts the app sees. Each account counts only its own
/// scripts, so the sum is the whole wallet's.
pub(super) fn net_amount(state: &WalletState, tx: &Transaction) -> i64 {
    let (mut sent, mut received) = (0u128, 0u128);
    for (account, wallet) in state.aggregate.wallets() {
        if state.shown(account) {
            let (wallet_sent, wallet_received) = wallet.sent_and_received(tx);
            sent += u128::from(wallet_sent.to_sat());
            received += u128::from(wallet_received.to_sat());
        }
    }
    let net =
        i128::try_from(received).unwrap_or(i128::MAX) - i128::try_from(sent).unwrap_or(i128::MAX);
    i64::try_from(net).unwrap_or(if net < 0 { i64::MIN } else { i64::MAX })
}

fn event_transaction(state: &WalletState, listed: &Listed, now: u64) -> OnchainEventTransaction {
    let tx = &listed.tx;
    let network = state.network;
    let amount_sats = net_amount(state, tx);
    let fee_sats = transaction_fee(&state.aggregate, tx);
    let weight = tx.weight().to_wu();
    let mine = |script: &bitcoin::Script| {
        state
            .aggregate
            .wallets()
            .iter()
            .any(|(account, wallet)| state.shown(account) && wallet.is_mine(script.into()))
    };
    let outputs: Vec<TxOutput> = tx
        .output
        .iter()
        .zip(0u32..)
        .map(|(output, n)| {
            let address = Address::from_script(&output.script_pubkey, network).ok();
            let kind = address.as_ref().and_then(Address::address_type);
            TxOutput {
                scriptpubkey: hex::encode(output.script_pubkey.as_bytes()),
                scriptpubkey_type: match kind {
                    Some(AddressType::P2pkh) => Some("p2pkh".into()),
                    Some(AddressType::P2sh) => Some("p2sh".into()),
                    Some(AddressType::P2wpkh) => Some("p2wpkh".into()),
                    Some(AddressType::P2wsh) => Some("p2wsh".into()),
                    Some(AddressType::P2tr) => Some("p2tr".into()),
                    _ => None,
                },
                scriptpubkey_address: address.map(|address| address.to_string()),
                value: i64::try_from(output.value.to_sat()).unwrap_or(i64::MAX),
                n,
            }
        })
        .collect();
    // The wallet's address an incoming payment pays, the first other one for a payment:
    // the first such output that has an address.
    let incoming = amount_sats >= 0;
    let address = tx
        .output
        .iter()
        .zip(&outputs)
        .filter(|(output, _)| mine(&output.script_pubkey) == incoming)
        .find_map(|(_, output)| output.scriptpubkey_address.clone());
    OnchainEventTransaction {
        amount_sats,
        fee_sats,
        fee_rate: fee_sats.filter(|_| weight > 0).map(|fee| OnchainFeeRate {
            sat_per_kwu: fee.saturating_mul(1000) / weight,
        }),
        address,
        first_seen: listed.first_seen.unwrap_or(now),
        inputs: tx
            .input
            .iter()
            .map(|input| TxInput {
                txid: input.previous_output.txid.to_string(),
                vout: input.previous_output.vout,
                scriptsig: hex::encode(input.script_sig.as_bytes()),
                witness: input.witness.iter().map(hex::encode).collect(),
                sequence: input.sequence.to_consensus_u32(),
            })
            .collect(),
        outputs,
    }
}

/// The transactions the comparison leaves as they were reported: one whose only
/// broadcast is being handed to a server, and the one it replaces. The answer decides
/// whether the wallet keeps the transaction, and a refused one leaves no event.
fn held(state: &WalletState) -> HashSet<Txid> {
    state
        .sends
        .unanswered(true)
        .into_iter()
        .flat_map(|(txid, replaces)| std::iter::once(txid).chain(replaces))
        .collect()
}

/// What changed between the reported list and `now`, and the list that is reported once
/// those events are stored.
pub(super) fn changes(
    state: &WalletState,
    now: &HashMap<Txid, Listed>,
) -> (Vec<OnchainWalletEvent>, Reported) {
    let held = held(state);
    let at = now_secs();
    let mut next = Reported::with_capacity(now.len());
    let mut events = Vec::new();
    for (txid, listed) in now {
        if held.contains(txid) {
            continue;
        }
        let block = listed.block.map(|anchor| anchor.block_id);
        next.insert(*txid, (Arc::clone(&listed.tx), block));
        let before = state.reported.get(txid).map(|(_, block)| *block);
        if before == Some(block) {
            continue;
        }
        let transaction = || event_transaction(state, listed, at);
        let kind = match (listed.block, before) {
            (Some(anchor), _) => OnchainWalletEventKind::Confirmed {
                transaction: transaction(),
                block_hash: anchor.block_id.hash.to_string(),
                block_height: anchor.block_id.height,
                block_time: anchor.confirmation_time,
            },
            (None, None) => OnchainWalletEventKind::Received {
                transaction: transaction(),
            },
            (None, Some(_)) => OnchainWalletEventKind::Reorged,
        };
        events.push(OnchainWalletEvent {
            id: 0,
            txid: txid.to_string(),
            own: matches!(kind, OnchainWalletEventKind::Received { .. }) && state.sends.made(txid),
            history: before.is_none() && listed.scanned,
            kind,
        });
        // A fee bump of a transaction that had left the list before, as a dropped one:
        // nothing else tells that the new one stands in its place.
        let replaced = state.sends.replaces(txid).filter(|old| {
            before.is_none() && !now.contains_key(old) && !state.reported.contains_key(old)
        });
        if let Some(old) = replaced {
            events.push(OnchainWalletEvent {
                id: 0,
                txid: old.to_string(),
                own: true,
                history: false,
                kind: OnchainWalletEventKind::Replaced {
                    conflicts: vec![txid.to_string()],
                },
            });
        }
    }
    for txid in &held {
        if let Some(reported) = state.reported.get(txid) {
            next.insert(*txid, reported.clone());
        }
    }
    let gone: Vec<(&Txid, &Arc<Transaction>)> = state
        .reported
        .iter()
        .filter(|(txid, _)| !next.contains_key(*txid))
        .map(|(txid, (tx, _))| (txid, tx))
        .collect();
    if !gone.is_empty() {
        let spenders: HashMap<OutPoint, Txid> = next
            .iter()
            .flat_map(|(txid, (tx, _))| tx.input.iter().map(|input| (input.previous_output, *txid)))
            .collect();
        for (txid, tx) in gone {
            let mut conflicts: Vec<Txid> = tx
                .input
                .iter()
                .filter_map(|input| spenders.get(&input.previous_output).copied())
                .collect();
            conflicts.sort();
            conflicts.dedup();
            let (own, kind) = if conflicts.is_empty() {
                (state.sends.dismissed(txid), OnchainWalletEventKind::Evicted)
            } else {
                (
                    conflicts.iter().all(|conflict| state.sends.made(conflict)),
                    OnchainWalletEventKind::Replaced {
                        conflicts: conflicts.iter().map(Txid::to_string).collect(),
                    },
                )
            };
            events.push(OnchainWalletEvent {
                id: 0,
                txid: txid.to_string(),
                own,
                history: false,
                kind,
            });
        }
    }
    // A replacement is told before what it replaced, so its activity is there to take
    // over from the old one. The txid makes the order the same for the same change.
    let rank = |kind: &OnchainWalletEventKind| match kind {
        OnchainWalletEventKind::Received { .. } => 0,
        OnchainWalletEventKind::Confirmed { .. } => 1,
        OnchainWalletEventKind::Reorged => 2,
        OnchainWalletEventKind::Replaced { .. } => 3,
        OnchainWalletEventKind::Evicted => 4,
    };
    events.sort_by(|a, b| (rank(&a.kind), &a.txid).cmp(&(rank(&b.kind), &b.txid)));
    (events, next)
}

/// The reported list of a wallet that was just opened: the list itself, since events and
/// the changes they tell are stored together.
///
/// One case differs. The events of a send wait for the broadcast's answer, and a process
/// that ended before the answer never stored them. Nothing is in flight after a restart,
/// so a transaction whose row is still `Unknown` after one attempt counts as not
/// reported, and the first write tells it again. This repeats the event at every open
/// until a sync or an answer settles the row; it never loses one.
pub(super) fn reported_at_open(state: &WalletState) -> Reported {
    let now = listed(state);
    let mut reported: Reported = now
        .iter()
        .map(|(txid, listed)| {
            let block = listed.block.map(|anchor| anchor.block_id);
            (*txid, (Arc::clone(&listed.tx), block))
        })
        .collect();
    let unanswered: HashMap<Txid, Option<Txid>> =
        state.sends.unanswered(false).into_iter().collect();
    // First every unanswered transaction leaves, then what they replaced comes back, so
    // the order of the rows does not matter.
    let untold: Vec<Txid> = unanswered
        .keys()
        .filter(|txid| reported.remove(*txid).is_some())
        .copied()
        .collect();
    for txid in untold {
        // What it replaced was listed until then, unless its row says it was dropped. An
        // unanswered one it replaced may have been told as well, and so on down the bumps.
        let mut replaces = unanswered.get(&txid).copied().flatten();
        while let Some(replaced) = replaces {
            if let Some(tx) = state.sends.standing(&replaced) {
                reported.entry(replaced).or_insert((tx, None));
            }
            replaces = unanswered.get(&replaced).copied().flatten();
        }
    }
    reported
}

impl OnchainWallet {
    fn store(&self) -> Result<Arc<super::Store>, OnchainWalletError> {
        self.read_state(|state| Ok(Arc::clone(&state.store)))
    }

    /// Whether the stored events do not tell the whole list yet: a change waits for a
    /// write, a broadcast for its answer, or the wallet is stopped.
    #[cfg(test)]
    pub(in super::super) fn events_wait_for_test(&self) -> bool {
        self.lock_state().unwrap().as_ref().is_none_or(|state| {
            !held(state).is_empty() || !changes(state, &listed(state)).0.is_empty()
        })
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl OnchainWallet {
    /// The oldest events that are not acknowledged, oldest first, at most `limit` (and at
    /// most 1,000). Read from the store, with no network call and without waiting for a
    /// sync. Read after `sync`, after every call that sends or bumps, and at start.
    ///
    /// Handle the events in order and acknowledge the last one handled. An app that stops
    /// between the two reads the same events again.
    pub async fn list_pending_events(
        self: Arc<Self>,
        limit: u32,
    ) -> Result<Vec<OnchainWalletEvent>, OnchainWalletError> {
        self.call("onchain wallet list events", move |wallet| {
            wallet
                .store()?
                .pending_events(limit.min(MAX_EVENTS_PER_READ))
        })
        .await
    }

    /// Deletes the events with an id up to `up_to_id`. An id that is unknown or was
    /// acknowledged before is not an error.
    pub async fn acknowledge_events(
        self: Arc<Self>,
        up_to_id: u64,
    ) -> Result<(), OnchainWalletError> {
        self.call("onchain wallet acknowledge events", move |wallet| {
            wallet.store()?.acknowledge_events(up_to_id)
        })
        .await
    }
}
