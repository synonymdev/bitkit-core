//! How the wallet's unspent outputs count: for the balance and for what a send may spend.
//! Both read the same classes, so they always agree.

use std::collections::{HashMap, HashSet};

use bdk_chain::ChainPosition;
use bdk_wallet::LocalOutput;
use bitcoin::Txid;

use super::super::types::OnchainWalletAccount;
use super::Aggregate;

/// Blocks before a coinbase output can be spent.
const COINBASE_MATURITY: u32 = 100;
/// How far back a chain of unconfirmed transactions is followed. Nodes relay at most 25.
const MAX_UNCONFIRMED_DEPTH: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CoinClass {
    /// In a block, and mature when it is a coinbase output.
    Confirmed,
    /// A coinbase output with fewer than 100 confirmations.
    Immature,
    /// Unconfirmed, in a transaction only this wallet could have made.
    TrustedPending,
    /// Unconfirmed, with a sender who can still replace or double spend it.
    UntrustedPending,
}

/// Sums of the unspent outputs by class, in satoshis.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Totals {
    pub confirmed: u64,
    pub immature: u64,
    pub trusted_pending: u64,
    pub untrusted_pending: u64,
}

impl Totals {
    pub(super) fn total(&self) -> u64 {
        self.confirmed
            .saturating_add(self.immature)
            .saturating_add(self.trusted_pending)
            .saturating_add(self.untrusted_pending)
    }

    /// What a send may spend, as ldk-node counts it.
    pub(super) fn spendable(&self, include_untrusted_pending: bool) -> u64 {
        let spendable = self.confirmed.saturating_add(self.trusted_pending);
        if include_untrusted_pending {
            spendable.saturating_add(self.untrusted_pending)
        } else {
            spendable
        }
    }

    pub(super) fn add(&mut self, class: CoinClass, sats: u64) {
        let slot = match class {
            CoinClass::Confirmed => &mut self.confirmed,
            CoinClass::Immature => &mut self.immature,
            CoinClass::TrustedPending => &mut self.trusted_pending,
            CoinClass::UntrustedPending => &mut self.untrusted_pending,
        };
        *slot = slot.saturating_add(sats);
    }
}

/// Which transactions the wallets count, read once for a pass over the coins.
pub(super) struct Counted<'a> {
    aggregate: &'a Aggregate,
    /// The confirmed transactions with the height of their block.
    confirmed: HashMap<Txid, u32>,
    pending: HashSet<Txid>,
}

impl<'a> Counted<'a> {
    pub(super) fn new(aggregate: &'a Aggregate) -> Self {
        let mut confirmed = HashMap::new();
        let mut pending = HashSet::new();
        for wallet in aggregate.wallets().values() {
            for tx in wallet.transactions() {
                match &tx.chain_position {
                    ChainPosition::Confirmed { anchor, .. } => {
                        confirmed.insert(tx.tx_node.txid, anchor.block_id.height);
                    }
                    ChainPosition::Unconfirmed { .. } => {
                        pending.insert(tx.tx_node.txid);
                    }
                }
            }
        }
        Self {
            aggregate,
            confirmed,
            pending,
        }
    }

    pub(super) fn aggregate(&self) -> &'a Aggregate {
        self.aggregate
    }

    /// The height of the block `txid` is in, when the wallets count it as confirmed.
    pub(super) fn confirmed_height(&self, txid: &Txid) -> Option<u32> {
        self.confirmed.get(txid).copied()
    }

    /// Pending in every account that has it. An account that is behind can hold as
    /// pending what another has in a block, which is then confirmed.
    pub(super) fn is_pending(&self, txid: &Txid) -> bool {
        self.pending.contains(txid) && !self.confirmed.contains_key(txid)
    }

    /// Whether the wallets count `txid`, confirmed or pending.
    pub(super) fn counts(&self, txid: &Txid) -> bool {
        self.confirmed.contains_key(txid) || self.pending.contains(txid)
    }

    /// Whether the unconfirmed transaction `txid` can only have been made by this wallet,
    /// so only this wallet can replace it: every input spends an output of ours, in a
    /// transaction that is confirmed or trusted the same way. The keychain an output sits
    /// on says nothing: anyone can pay to a change address.
    fn is_trusted(&self, txid: Txid, seen: &mut HashSet<Txid>) -> bool {
        if seen.len() >= MAX_UNCONFIRMED_DEPTH || !self.pending.contains(&txid) {
            return false;
        }
        if !seen.insert(txid) {
            // Reached before on another branch, and that branch decides.
            return true;
        }
        let Some(tx) = self
            .aggregate
            .wallets()
            .values()
            .find_map(|wallet| wallet.tx_graph().get_tx(txid))
        else {
            return false;
        };
        if tx.is_coinbase() || tx.input.is_empty() {
            return false;
        }
        tx.input.iter().all(|input| {
            let outpoint = input.previous_output;
            let ours = self.aggregate.wallets().values().any(|wallet| {
                wallet
                    .tx_graph()
                    .get_txout(outpoint)
                    .is_some_and(|txout| wallet.is_mine(txout.script_pubkey.clone()))
            });
            ours && (self.confirmed.contains_key(&outpoint.txid)
                || self.is_trusted(outpoint.txid, seen))
        })
    }

    /// The class of an unspent output of a wallet whose tip is at `tip_height`.
    pub(super) fn classify(&self, tip_height: u32, output: &LocalOutput) -> CoinClass {
        match &output.chain_position {
            ChainPosition::Confirmed { anchor, .. } => {
                let coinbase = self.aggregate.wallets().values().any(|wallet| {
                    wallet
                        .tx_graph()
                        .get_tx(output.outpoint.txid)
                        .is_some_and(|tx| tx.is_coinbase())
                });
                let age = tip_height.saturating_sub(anchor.block_id.height);
                if coinbase && age.saturating_add(1) < COINBASE_MATURITY {
                    CoinClass::Immature
                } else {
                    CoinClass::Confirmed
                }
            }
            ChainPosition::Unconfirmed { .. } => {
                if self.is_trusted(output.outpoint.txid, &mut HashSet::new()) {
                    CoinClass::TrustedPending
                } else {
                    CoinClass::UntrustedPending
                }
            }
        }
    }
}

/// The totals of the accounts `counted` lets through.
pub(super) fn totals(
    aggregate: &Aggregate,
    counted: impl Fn(&OnchainWalletAccount) -> bool,
) -> Totals {
    let view = Counted::new(aggregate);
    let mut totals = Totals::default();
    for (account, wallet) in aggregate.wallets() {
        if !counted(account) {
            continue;
        }
        let tip_height = wallet.latest_checkpoint().height();
        for output in wallet.list_unspent() {
            if output.is_spent {
                continue;
            }
            totals.add(
                view.classify(tip_height, &output),
                output.txout.value.to_sat(),
            );
        }
    }
    totals
}
