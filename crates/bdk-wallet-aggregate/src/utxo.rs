// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! UTXO weight calculation, PSBT preparation, and coin selection helpers.

use std::collections::HashMap;
use std::fmt::Debug;
use std::hash::Hash;

#[allow(deprecated)]
use bdk_wallet::coin_selection::CoinSelectionAlgorithm as BdkCoinSelectionAlgorithm;
use bdk_wallet::coin_selection::{
	BranchAndBoundCoinSelection, LargestFirstCoinSelection, OldestFirstCoinSelection,
	SingleRandomDraw,
};
use bdk_wallet::{LocalOutput, PersistedWallet, WalletPersister, WeightedUtxo};
use bip39::rand::rngs::OsRng;
use bitcoin::{psbt, Amount, FeeRate, OutPoint, Script, ScriptBuf, TxOut, Weight};

use crate::types::{CoinSelectionAlgorithm, Error, UtxoPsbtInfo};

/// Minimum economical output value (dust limit).
pub const DUST_LIMIT_SATS: u64 = 546;

/// Weight of the parts of a payment transaction that do not scale with the
/// number of selected inputs: the transaction overhead (version, segwit
/// marker/flag, input/output count varints, locktime) plus one recipient
/// output.
///
/// BDK's `CoinSelectionAlgorithm::coin_select` only adds the *per-input*
/// satisfaction fee on top of `target_amount`; it does not account for this
/// fixed overhead. The transaction builder, however, pays for the whole
/// transaction. To make a selection returned here acceptable to the builder
/// for the same target and fee rate, the selection target must be inflated by
/// the fee for this fixed overhead. See
/// https://github.com/synonymdev/ldk-node/issues/104.
///
/// When the recipient script is available, its exact serialized output weight
/// is used. APIs without a recipient retain the conservative standard-output
/// allowance below.
/// Conservative fallback for public selection APIs without a recipient script:
/// 42 WU transaction overhead + 204 WU for a 40-byte v2 witness program output = 246 WU.
const TX_ENVELOPE_WEIGHT: Weight = Weight::from_wu(42);
const CONSERVATIVE_PAYMENT_OVERHEAD: Weight = Weight::from_wu(246);

/// Calculate the satisfaction weight for a UTXO based on its script type.
pub fn calculate_utxo_weight(script_pubkey: &ScriptBuf) -> Weight {
	if script_pubkey.is_p2wpkh() {
		Weight::from_wu(107)
	} else if script_pubkey.is_p2tr() {
		Weight::from_wu(65)
	} else if script_pubkey.is_p2sh() {
		Weight::from_wu(199)
	} else {
		Weight::from_wu(428)
	}
}

/// Find the descriptor satisfaction weight for a wallet-owned outpoint.
pub(crate) fn satisfaction_weight_for_outpoint<K, P>(
	outpoint: OutPoint, wallets: &HashMap<K, PersistedWallet<P>>,
) -> Option<Weight>
where
	K: Eq + Hash + Copy + Debug,
	P: WalletPersister,
{
	for wallet in wallets.values() {
		let keychain = if let Some(utxo) = wallet.get_utxo(outpoint) {
			Some(utxo.keychain)
		} else {
			wallet
				.get_tx(outpoint.txid)
				.and_then(|tx| tx.tx_node.tx.output.get(outpoint.vout as usize).cloned())
				.and_then(|txout| wallet.derivation_of_spk(txout.script_pubkey))
				.map(|(keychain, _)| keychain)
		};

		if let Some(weight) = keychain
			.and_then(|keychain| wallet.public_descriptor(keychain).max_weight_to_satisfy().ok())
		{
			return Some(weight);
		}
	}

	None
}

/// Prepare UTXO information needed to add local outputs as foreign UTXOs in a
/// cross-wallet PSBT.
pub fn prepare_utxos_for_psbt<K, P>(
	utxos: &[LocalOutput], wallets: &HashMap<K, PersistedWallet<P>>, primary_key: &K,
) -> Result<Vec<UtxoPsbtInfo>, Error>
where
	K: Eq + Hash + Copy + Debug,
	P: WalletPersister,
{
	let mut result = Vec::with_capacity(utxos.len());

	for utxo in utxos {
		let is_primary =
			wallets.get(primary_key).map(|w| w.get_utxo(utxo.outpoint).is_some()).unwrap_or(false);

		let weight = satisfaction_weight_for_outpoint(utxo.outpoint, wallets)
			.unwrap_or_else(|| calculate_utxo_weight(&utxo.txout.script_pubkey));

		let mut psbt_input =
			psbt::Input { witness_utxo: Some(utxo.txout.clone()), ..Default::default() };

		// Always include the full previous transaction (non_witness_utxo).
		// BDK requires this for foreign UTXOs during PSBT construction to
		// guard against the SegWit fee vulnerability, even for witness inputs.
		let mut found_tx = false;
		for wallet in wallets.values() {
			if let Some(tx_node) = wallet.get_tx(utxo.outpoint.txid) {
				psbt_input.non_witness_utxo = Some(tx_node.tx_node.tx.as_ref().clone());
				found_tx = true;
				break;
			}
		}

		if !found_tx {
			return Err(Error::UtxoNotFoundLocally(utxo.outpoint));
		}

		result.push(UtxoPsbtInfo { outpoint: utxo.outpoint, psbt_input, weight, is_primary });
	}

	Ok(result)
}

/// Prepare outpoints for PSBT by looking them up across all wallets.
pub fn prepare_outpoints_for_psbt<K, P>(
	outpoints: &[OutPoint], wallets: &HashMap<K, PersistedWallet<P>>, primary_key: &K,
) -> Result<Vec<UtxoPsbtInfo>, Error>
where
	K: Eq + Hash + Copy + Debug,
	P: WalletPersister,
{
	let utxos: Vec<LocalOutput> = outpoints
		.iter()
		.filter_map(|outpoint| {
			wallets.values().find_map(|w| w.get_utxo(*outpoint).filter(|u| !u.is_spent))
		})
		.collect();

	if utxos.len() != outpoints.len() {
		log::error!("Some outpoints were not found in any wallet");
		return Err(Error::WalletOperationFailed);
	}

	prepare_utxos_for_psbt(&utxos, wallets, primary_key)
}

/// Add UTXO information to a BDK `TxBuilder`.
pub fn add_utxos_to_tx_builder<Cs>(
	tx_builder: &mut bdk_wallet::TxBuilder<'_, Cs>, utxo_infos: &[UtxoPsbtInfo],
) -> Result<(), Error> {
	for info in utxo_infos {
		if info.is_primary {
			tx_builder.add_utxo(info.outpoint).map_err(|e| {
				log::error!("Failed to add primary UTXO {:?}: {}", info.outpoint, e);
				Error::OnchainTxCreationFailed
			})?;
		} else {
			tx_builder
				.add_foreign_utxo_with_sequence(
					info.outpoint,
					info.psbt_input.clone(),
					info.weight,
					bitcoin::Sequence::ENABLE_RBF_NO_LOCKTIME,
				)
				.map_err(|e| {
					log::error!("Failed to add foreign UTXO {:?}: {}", info.outpoint, e);
					Error::OnchainTxCreationFailed
				})?;
		}
	}
	Ok(())
}

pub(crate) struct SelectionRequest<'a, K, P> {
	pub(crate) target_amount: u64,
	pub(crate) available_utxos: Vec<LocalOutput>,
	pub(crate) fee_rate: FeeRate,
	pub(crate) algorithm: CoinSelectionAlgorithm,
	pub(crate) drain_script: &'a Script,
	pub(crate) excluded_outpoints: &'a [OutPoint],
	pub(crate) wallets: &'a HashMap<K, PersistedWallet<P>>,
	pub(crate) recipient_script: Option<&'a Script>,
	pub(crate) include_payment_overhead: bool,
}

/// Run coin selection across UTXOs from any wallet.
pub(crate) fn select_utxos_with_algorithm<K, P>(
	request: SelectionRequest<'_, K, P>,
) -> Result<Vec<OutPoint>, Error>
where
	K: Eq + Hash + Copy + Debug,
	P: WalletPersister,
{
	select_utxos_with_algorithm_inner(request)
}

/// Run coin selection for a precomputed fee deficit, without adding payment
/// transaction overhead a second time.
pub(crate) fn select_utxos_for_deficit<K, P>(
	target_amount: u64, available_utxos: Vec<LocalOutput>, fee_rate: FeeRate,
	algorithm: CoinSelectionAlgorithm, drain_script: &Script, excluded_outpoints: &[OutPoint],
	wallets: &HashMap<K, PersistedWallet<P>>,
) -> Result<Vec<OutPoint>, Error>
where
	K: Eq + Hash + Copy + Debug,
	P: WalletPersister,
{
	select_utxos_with_algorithm_inner(SelectionRequest {
		target_amount,
		available_utxos,
		fee_rate,
		algorithm,
		drain_script,
		excluded_outpoints,
		wallets,
		recipient_script: None,
		include_payment_overhead: false,
	})
}

fn select_utxos_with_algorithm_inner<K, P>(
	request: SelectionRequest<'_, K, P>,
) -> Result<Vec<OutPoint>, Error>
where
	K: Eq + Hash + Copy + Debug,
	P: WalletPersister,
{
	let SelectionRequest {
		target_amount,
		available_utxos,
		fee_rate,
		algorithm,
		drain_script,
		excluded_outpoints,
		wallets,
		recipient_script,
		include_payment_overhead,
	} = request;
	let safe_utxos: Vec<LocalOutput> = available_utxos
		.into_iter()
		.filter(|utxo| !excluded_outpoints.contains(&utxo.outpoint))
		.collect();

	if safe_utxos.is_empty() {
		log::error!("No spendable UTXOs available after filtering");
		return Err(Error::NoSpendableOutputs);
	}

	let weighted_utxos: Vec<WeightedUtxo> = safe_utxos
		.iter()
		.map(|utxo| {
			// Find the wallet that actually owns this UTXO and use its
			// descriptor for an accurate satisfaction weight. Falls back to
			// script-type heuristic if no wallet claims the output.
			let satisfaction_weight = satisfaction_weight_for_outpoint(utxo.outpoint, wallets)
				.unwrap_or_else(|| calculate_utxo_weight(&utxo.txout.script_pubkey));

			WeightedUtxo { satisfaction_weight, utxo: bdk_wallet::Utxo::Local(utxo.clone()) }
		})
		.collect();

	// A coin worth no more than the fee to spend it lowers what a selection can pay. BDK's
	// Branch and Bound drops such coins, but the random draw it falls back to does not, and
	// then fails on a wallet whose other coins would have paid.
	let weighted_utxos = economical_utxos(weighted_utxos, fee_rate)?;

	let total_available: u64 = weighted_utxos
		.iter()
		.fold(0u64, |acc, u| acc.saturating_add(u.utxo.txout().value.to_sat()));
	if total_available < target_amount {
		return Err(Error::InsufficientFunds);
	}

	// BDK's coin selection accounts for input fees, while the transaction
	// builder also charges the fixed transaction envelope and recipient output.
	let target = if include_payment_overhead {
		let payment_overhead = recipient_script
			.map(|script| TX_ENVELOPE_WEIGHT + recipient_output_weight(script))
			.unwrap_or(CONSERVATIVE_PAYMENT_OVERHEAD);
		let base_fee = fee_rate.fee_wu(payment_overhead).ok_or(Error::InvalidFeeRate)?;
		Amount::from_sat(target_amount).checked_add(base_fee).ok_or(Error::InsufficientFunds)?
	} else {
		Amount::from_sat(target_amount)
	};
	let mut rng = OsRng;

	let chosen = match algorithm {
		CoinSelectionAlgorithm::BranchAndBound => {
			BranchAndBoundCoinSelection::<SingleRandomDraw>::default().coin_select(
				vec![],
				weighted_utxos.clone(),
				fee_rate,
				target,
				drain_script,
				&mut rng,
			)
		},
		CoinSelectionAlgorithm::LargestFirst => LargestFirstCoinSelection.coin_select(
			vec![],
			weighted_utxos.clone(),
			fee_rate,
			target,
			drain_script,
			&mut rng,
		),
		CoinSelectionAlgorithm::OldestFirst => OldestFirstCoinSelection.coin_select(
			vec![],
			weighted_utxos.clone(),
			fee_rate,
			target,
			drain_script,
			&mut rng,
		),
		CoinSelectionAlgorithm::SingleRandomDraw => SingleRandomDraw.coin_select(
			vec![],
			weighted_utxos.clone(),
			fee_rate,
			target,
			drain_script,
			&mut rng,
		),
	};
	// Largest first pays the target whenever any set of these coins can: it spends the fewest
	// inputs for a value. So it decides between "this algorithm found nothing" and "the
	// coins cannot pay", and a wallet of many small coins is never refused while it has funds.
	let result = match chosen {
		Ok(result) => result,
		Err(e) => {
			log::debug!("{:?} selection found nothing ({}), trying largest first", algorithm, e);
			LargestFirstCoinSelection
				.coin_select(vec![], weighted_utxos, fee_rate, target, drain_script, &mut rng)
				.map_err(|e| {
					log::debug!("Coin selection failed: {}", e);
					Error::InsufficientFunds
				})?
		},
	};

	let selected_outputs: Vec<LocalOutput> = result
		.selected
		.into_iter()
		.filter_map(|utxo| match utxo {
			bdk_wallet::Utxo::Local(local) => Some(local),
			_ => None,
		})
		.collect();

	log::debug!(
		"Selected {} UTXOs using {:?} algorithm for target {} sats",
		selected_outputs.len(),
		algorithm,
		target_amount,
	);
	Ok(selected_outputs.into_iter().map(|u| u.outpoint).collect())
}

/// Drops the coins that cost at least their value to spend at `fee_rate`.
fn economical_utxos(
	weighted_utxos: Vec<WeightedUtxo>, fee_rate: FeeRate,
) -> Result<Vec<WeightedUtxo>, Error> {
	let base_weight = bitcoin::TxIn::default().segwit_weight();
	let mut economical = Vec::with_capacity(weighted_utxos.len());
	for utxo in weighted_utxos {
		let weight =
			base_weight.checked_add(utxo.satisfaction_weight).ok_or(Error::InvalidFeeRate)?;
		let spend_fee = fee_rate.fee_wu(weight).ok_or(Error::InvalidFeeRate)?;
		if utxo.utxo.txout().value > spend_fee {
			economical.push(utxo);
		}
	}
	if economical.is_empty() {
		return Err(Error::InsufficientFunds);
	}
	Ok(economical)
}

fn recipient_output_weight(recipient_script: &Script) -> Weight {
	TxOut { value: Amount::ZERO, script_pubkey: recipient_script.to_owned() }.weight()
}
