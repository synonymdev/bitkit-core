// Bitcoin Dev Kit
// Written in 2020 by Alekos Filini <alekos.filini@gmail.com>
//
// Copyright (c) 2020-2021 Bitcoin Dev Kit Developers
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE
// or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// You may not use this file except in accordance with one or both of these
// licenses.
//
// Used here under the MIT license:
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of
// this software and associated documentation files (the "Software"), to deal in
// the Software without restriction, including without limitation the rights to
// use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of
// the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS
// FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
// COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
// IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
// CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//! A copy of the coin selection and fee arithmetic of `bdk` 0.30.2
//! (`src/wallet/coin_selection.rs`, `FeeRate` of `src/types.rs` and the fee steps of
//! `Wallet::create_tx`), adapted to `bdk_wallet`'s `CoinSelectionAlgorithm`. Composing ran on
//! it until this module left `bdk` 0.30, and it is kept so that a compose still picks the same
//! coins and pays the same fee: the rate is an `f32` in sat/vB, every part of the fee is
//! rounded up on its own, and an input weighs what miniscript's former
//! `max_satisfaction_weight` says. `bdk_wallet`'s builder is given a zero fee rate and learns
//! the fee from the selection.
//!
//! synonymdev/bitkit-core#299 replaces this with `bdk_wallet`'s own selection and deletes
//! this file.

use bdk_wallet::coin_selection::{
    CoinSelectionAlgorithm, CoinSelectionResult, Excess, InsufficientFunds,
};
use bdk_wallet::{KeychainKind, Utxo, Wallet, WeightedUtxo};
use bitcoin::consensus::encode::{serialize, VarInt};
use bitcoin::hashes::Hash;
use bitcoin::{Amount, FeeRate, Script, ScriptBuf};
use rand::seq::SliceRandom;
use rand::RngCore;

use super::types::CoinSelection;

/// prev_txid (32 bytes) + prev_vout (4 bytes) + sequence (4 bytes)
const TXIN_BASE_WEIGHT: u64 = (32 + 4 + 4) * 4;
const BNB_TOTAL_TRIES: usize = 100_000;
/// The size of a change output that branch and bound assumes: a P2WPKH one.
const SIZE_OF_CHANGE: u64 = 8 + 1 + 22;

/// A fee rate in sat/vB as 0.30 held it.
#[derive(Debug, Clone, Copy)]
struct OldFeeRate(f32);

impl OldFeeRate {
    /// Weight is rounded up to whole vbytes first, as 0.30 did.
    fn fee_wu(self, weight: u64) -> u64 {
        self.fee_vb(weight.div_ceil(4))
    }

    fn fee_vb(self, vbytes: u64) -> u64 {
        (self.0 * vbytes as f32).ceil() as u64
    }
}

/// One of 0.30's algorithms, with what 0.30's builder had worked out before it ran.
#[derive(Debug)]
pub(super) struct OldCoinSelection {
    algorithm: CoinSelection,
    fee_rate: OldFeeRate,
    /// The fee of the transaction without its inputs.
    base_fee: u64,
    /// What satisfying an input weighs, for the external and the internal keychain.
    satisfaction_weight: [u64; 2],
}

/// 0.30's wording for coins that do not cover the payment and its fee.
pub(super) fn insufficient_funds_message(error: &InsufficientFunds) -> String {
    format!(
        "Insufficient funds: {} sat available of {} sat needed",
        error.available.to_sat(),
        error.needed.to_sat()
    )
}

struct Candidate {
    utxo: Utxo,
    value: u64,
    fee: u64,
    effective_value: i64,
    /// `u32::MAX` in the mempool.
    height: u32,
}

impl OldCoinSelection {
    /// `fee_rate` is in sat/vB. `recipients` are the outputs the transaction has before any
    /// change, and `wallet` the one whose coins are spent.
    pub(super) fn new(
        algorithm: CoinSelection,
        fee_rate: f32,
        recipients: &[(ScriptBuf, Amount)],
        wallet: &Wallet,
    ) -> Self {
        let fee_rate = OldFeeRate(fee_rate);
        // Version, the counts of inputs and outputs, the outputs and the lock time, as a
        // transaction without witness data.
        let outputs_size: usize = recipients
            .iter()
            .map(|(script, _)| 8 + serialize(script).len())
            .sum();
        let base_weight = (4 + 1 + VarInt::from(recipients.len()).size() + outputs_size + 4) * 4;
        // 0.30 added the two weight units of the SegWit marker and flag as a fee of their own.
        let base_fee = fee_rate.fee_wu(base_weight as u64) + fee_rate.fee_wu(2);
        #[allow(deprecated)]
        let satisfaction_weight =
            [KeychainKind::External, KeychainKind::Internal].map(|keychain| {
                wallet
                    .public_descriptor(keychain)
                    .max_satisfaction_weight()
                    .expect("a key descriptor can be satisfied") as u64
            });
        Self {
            algorithm,
            fee_rate,
            base_fee,
            satisfaction_weight,
        }
    }

    fn candidate(&self, weighted: WeightedUtxo) -> Candidate {
        let (keychain, height) = match &weighted.utxo {
            Utxo::Local(local) => (
                local.keychain,
                local
                    .chain_position
                    .confirmation_height_upper_bound()
                    .unwrap_or(u32::MAX),
            ),
            // The builder is given no foreign coins.
            Utxo::Foreign { .. } => (KeychainKind::External, u32::MAX),
        };
        let satisfaction = match keychain {
            KeychainKind::External => self.satisfaction_weight[0],
            KeychainKind::Internal => self.satisfaction_weight[1],
        };
        let value = weighted.utxo.txout().value.to_sat();
        let fee = self.fee_rate.fee_wu(TXIN_BASE_WEIGHT + satisfaction);
        Candidate {
            utxo: weighted.utxo,
            value,
            fee,
            effective_value: value as i64 - fee as i64,
            height,
        }
    }

    fn decide_change(&self, remaining_amount: u64, drain_script: &Script) -> Excess {
        let drain_output_len = serialize(drain_script).len() as u64 + 8;
        let change_fee = self.fee_rate.fee_vb(drain_output_len);
        let drain_val = remaining_amount.saturating_sub(change_fee);
        let dust_threshold = drain_script.minimal_non_dust().to_sat();
        if drain_val < dust_threshold {
            Excess::NoChange {
                dust_threshold: Amount::from_sat(dust_threshold),
                change_fee: Amount::from_sat(change_fee),
                remaining_amount: Amount::from_sat(remaining_amount),
            }
        } else {
            Excess::Change {
                amount: Amount::from_sat(drain_val),
                fee: Amount::from_sat(change_fee),
            }
        }
    }

    fn select_sorted(
        &self,
        candidates: impl Iterator<Item = (bool, Candidate)>,
        target_amount: u64,
        drain_script: &Script,
    ) -> Result<CoinSelectionResult, InsufficientFunds> {
        let mut selected_amount = 0u64;
        let mut fee_amount = 0u64;
        let mut selected = Vec::new();
        for (must_use, candidate) in candidates {
            if must_use || selected_amount < target_amount + fee_amount {
                fee_amount += candidate.fee;
                selected_amount += candidate.value;
                selected.push(candidate.utxo);
            } else {
                // 0.30 stopped at the first coin it did not need.
                break;
            }
        }

        let amount_needed_with_fees = target_amount + fee_amount;
        if selected_amount < amount_needed_with_fees {
            return Err(InsufficientFunds {
                needed: Amount::from_sat(amount_needed_with_fees),
                available: Amount::from_sat(selected_amount),
            });
        }
        let excess = self.decide_change(selected_amount - amount_needed_with_fees, drain_script);
        Ok(CoinSelectionResult {
            selected,
            fee_amount: Amount::from_sat(fee_amount),
            excess,
        })
    }

    fn result(
        mut selected: Vec<Candidate>,
        mut required: Vec<Candidate>,
        excess: Excess,
    ) -> CoinSelectionResult {
        selected.append(&mut required);
        let fee_amount = selected.iter().map(|c| c.fee).sum::<u64>();
        CoinSelectionResult {
            selected: selected.into_iter().map(|c| c.utxo).collect(),
            fee_amount: Amount::from_sat(fee_amount),
            excess,
        }
    }

    fn branch_and_bound<R: RngCore>(
        &self,
        required: Vec<Candidate>,
        optional: Vec<Candidate>,
        target_amount: u64,
        drain_script: &Script,
        rand: &mut R,
    ) -> Result<CoinSelectionResult, InsufficientFunds> {
        let mut optional: Vec<Candidate> = optional
            .into_iter()
            .filter(|c| c.effective_value.is_positive())
            .collect();
        let curr_value: i64 = required.iter().map(|c| c.effective_value).sum();
        let curr_available_value: i64 = optional.iter().map(|c| c.effective_value).sum();
        let cost_of_change = SIZE_OF_CHANGE as f32 * self.fee_rate.0;

        match u64::try_from(curr_available_value + curr_value) {
            Ok(total) if total >= target_amount => {}
            _ => {
                let (fees, value) = required
                    .iter()
                    .chain(optional.iter())
                    .fold((0, 0), |(fees, value), c| (fees + c.fee, value + c.value));
                return Err(InsufficientFunds {
                    needed: Amount::from_sat(target_amount + fees),
                    available: Amount::from_sat(value),
                });
            }
        }

        let target = i64::try_from(target_amount).expect("Bitcoin amount to fit into i64");
        if curr_value > target {
            let excess = self.decide_change((curr_value - target) as u64, drain_script);
            return Ok(Self::result(Vec::new(), required, excess));
        }

        optional.sort_unstable_by_key(|c| c.effective_value);
        optional.reverse();
        let picked = match bnb(
            &optional,
            curr_value,
            curr_available_value,
            target,
            cost_of_change,
        ) {
            Some((picks, value)) => {
                let mut picks = picks.into_iter();
                optional.retain(|_| picks.next().unwrap_or(false));
                (optional, value)
            }
            None => {
                // Single random draw.
                optional.shuffle(rand);
                let mut amount = curr_value;
                let mut drawn = Vec::new();
                for candidate in optional {
                    if amount >= target {
                        break;
                    }
                    amount += candidate.effective_value;
                    drawn.push(candidate);
                }
                (drawn, amount)
            }
        };
        let excess = self.decide_change((picked.1 - target) as u64, drain_script);
        Ok(Self::result(picked.0, required, excess))
    }
}

/// 0.30's search for coins that pay `target` with at most `cost_of_change` left over. Returns
/// which of `optional` (sorted, highest effective value first) to take and their value with
/// `curr_value`, or `None` where it finds no such set.
fn bnb(
    optional: &[Candidate],
    mut curr_value: i64,
    mut curr_available_value: i64,
    target: i64,
    cost_of_change: f32,
) -> Option<(Vec<bool>, i64)> {
    let mut current_selection: Vec<bool> = Vec::with_capacity(optional.len());
    let mut best_selection = Vec::new();
    let mut best_selection_value = None;

    for _ in 0..BNB_TOTAL_TRIES {
        let mut backtrack = false;
        if curr_value + curr_available_value < target || curr_value > target + cost_of_change as i64
        {
            backtrack = true;
        } else if curr_value >= target {
            backtrack = true;
            if best_selection_value.is_none() || curr_value < best_selection_value.unwrap() {
                best_selection.clone_from(&current_selection);
                best_selection_value = Some(curr_value);
            }
            if curr_value == target {
                break;
            }
        }

        if backtrack {
            while let Some(false) = current_selection.last() {
                current_selection.pop();
                curr_available_value += optional[current_selection.len()].effective_value;
            }
            if current_selection.last_mut().is_none() {
                if best_selection.is_empty() {
                    return None;
                }
                break;
            }
            if let Some(c) = current_selection.last_mut() {
                *c = false;
            }
            curr_value -= optional[current_selection.len() - 1].effective_value;
        } else {
            let candidate = &optional[current_selection.len()];
            curr_available_value -= candidate.effective_value;
            current_selection.push(true);
            curr_value += candidate.effective_value;
        }
    }

    if best_selection.is_empty() {
        return None;
    }
    Some((best_selection, best_selection_value.unwrap()))
}

impl CoinSelectionAlgorithm for OldCoinSelection {
    fn coin_select<R: RngCore>(
        &self,
        required_utxos: Vec<WeightedUtxo>,
        optional_utxos: Vec<WeightedUtxo>,
        _fee_rate: FeeRate,
        target_amount: Amount,
        drain_script: &Script,
        rand: &mut R,
    ) -> Result<CoinSelectionResult, InsufficientFunds> {
        // The builder's rate is zero, so its target is what the recipients get.
        let target_amount = target_amount.to_sat() + self.base_fee;
        // 0.30 listed coins in the order of its database's keys, and its unstable sorts and
        // the order of the inputs before the shuffle started from there.
        let in_database_order = |utxos: Vec<WeightedUtxo>| {
            let mut candidates: Vec<Candidate> =
                utxos.into_iter().map(|u| self.candidate(u)).collect();
            candidates.sort_by_key(|c| {
                let outpoint = c.utxo.outpoint();
                (outpoint.txid.to_byte_array(), outpoint.vout.to_le_bytes())
            });
            candidates
        };
        let required = in_database_order(required_utxos);
        let mut optional = in_database_order(optional_utxos);
        match self.algorithm {
            CoinSelection::BranchAndBound => {
                self.branch_and_bound(required, optional, target_amount, drain_script, rand)
            }
            CoinSelection::LargestFirst => {
                optional.sort_unstable_by_key(|c| c.value);
                let candidates = required
                    .into_iter()
                    .map(|c| (true, c))
                    .chain(optional.into_iter().rev().map(|c| (false, c)));
                self.select_sorted(candidates, target_amount, drain_script)
            }
            CoinSelection::OldestFirst => {
                optional.sort_unstable_by_key(|c| c.height);
                let candidates = required
                    .into_iter()
                    .map(|c| (true, c))
                    .chain(optional.into_iter().map(|c| (false, c)));
                self.select_sorted(candidates, target_amount, drain_script)
            }
        }
    }
}
