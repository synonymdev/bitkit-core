//! Generic transaction composition using BDK's TxBuilder.
//!
//! Produces signer-agnostic PSBTs that can be signed by any
//! PSBT-compatible hardware or software wallet (Trezor, Ledger, etc.).

use base64::{engine::general_purpose, Engine as _};
use bdk_wallet::error::CreateTxError;
use bitcoin::address::NetworkUnchecked;
use bitcoin::{Address as BdkAddress, Amount, FeeRate, Network as BdkNetwork};

use super::coin_selection::{insufficient_funds_message, OldCoinSelection};
use super::errors::AccountInfoError;
use super::implementation::{
    resolve_wallet_setup, run_account_info_blocking, wallet_over_scan, WalletSetup,
};
use super::synced_wallet::{ScanResult, SyncedWallet};
use super::types::{CoinSelection, ComposeOutput, ComposeParams, ComposeResult};
use super::wallet_cache::synced_database_snapshot;

/// Compose transactions for multiple fee rates, returning one PSBT per rate.
///
/// Syncs a cached BDK wallet for the extended key via Electrum (a full sync
/// on first use, incremental afterwards), then builds a PSBT for each
/// requested fee rate. The PSBTs include BIP32 derivation paths (when
/// `fingerprint` is provided) and are ready for signing by any PSBT-aware
/// signer without additional network calls.
pub async fn compose_transaction(params: ComposeParams) -> Vec<ComposeResult> {
    let num_rates = params.fee_rates.len();
    if num_rates == 0 {
        return vec![];
    }
    match compose_inner(params).await {
        Ok(results) => results,
        Err(e) => {
            let err = ComposeResult::Error {
                error: e.to_string(),
            };
            vec![err; num_rates]
        }
    }
}

async fn compose_inner(params: ComposeParams) -> Result<Vec<ComposeResult>, AccountInfoError> {
    let setup = resolve_wallet_setup(
        &params.wallet.extended_key,
        params.wallet.network,
        params.wallet.account_type,
        params.wallet.fingerprint.as_deref(),
    )?;

    // The cached wallet is keyed without the fingerprint, so composes with and
    // without one (fee estimates vs. signing) share one synced wallet.
    let sync_setup = resolve_wallet_setup(
        &params.wallet.extended_key,
        params.wallet.network,
        params.wallet.account_type,
        None,
    )?;

    validate_outputs(&params.outputs, setup.network)
        .map_err(|e| AccountInfoError::WalletError { error_details: e })?;

    for rate in &params.fee_rates {
        if !rate.is_finite() || *rate <= 0.0 {
            return Err(AccountInfoError::WalletError {
                error_details: format!("Fee rate must be a positive number, got {}", rate),
            });
        }
    }

    let electrum_url = params.wallet.electrum_url;
    let outputs = params.outputs;
    let fee_rates = params.fee_rates;
    let coin_selection = params.coin_selection;

    run_account_info_blocking("compose transaction", move || {
        let database = synced_database_snapshot(&sync_setup, &electrum_url)?;
        let mut wallet = wallet_from_database(&setup, database)?;

        let mut results = Vec::with_capacity(fee_rates.len());
        for rate in &fee_rates {
            let result = match build_psbt(
                &mut wallet,
                &outputs,
                *rate,
                setup.network,
                coin_selection.as_ref(),
            ) {
                Ok(r) => r,
                Err(msg) => ComposeResult::Error { error: msg },
            };
            results.push(result);
        }
        Ok(results)
    })
    .await
}

/// Build a wallet over a copy of what a sync learned, using the descriptors that
/// carry the key origin (when a fingerprint was given) so the PSBTs include
/// BIP32 derivations.
pub(crate) fn wallet_from_database(
    setup: &WalletSetup,
    database: ScanResult,
) -> Result<SyncedWallet, AccountInfoError> {
    wallet_over_scan(setup, database)
}

/// Build a PSBT from pre-validated outputs and fee rate.
///
/// The builder is `bdk_wallet`'s, set up to make the transaction `bdk` 0.30 made here:
/// version 1, the change address after the last one handed out, coinbase outputs held back
/// for 100 blocks, and the coins and the fee of [`OldCoinSelection`].
pub(crate) fn build_psbt(
    wallet: &mut SyncedWallet,
    outputs: &[ComposeOutput],
    fee_rate: f32,
    network: BdkNetwork,
    coin_selection: Option<&CoinSelection>,
) -> Result<ComposeResult, String> {
    let mut recipients = Vec::new();
    let mut drain_to = None;
    for output in outputs {
        match output {
            ComposeOutput::Payment {
                address,
                amount_sats,
            } => {
                let script = parse_address(address, network)?;
                recipients.push((script, Amount::from_sat(*amount_sats)));
            }
            ComposeOutput::SendMax { address } => {
                drain_to = Some(parse_address(address, network)?);
            }
            ComposeOutput::OpReturn { data_hex } => {
                let data =
                    hex::decode(data_hex).map_err(|e| format!("Invalid OP_RETURN hex: {}", e))?;
                let push_data = bitcoin::script::PushBytesBuf::try_from(data)
                    .map_err(|e| format!("OP_RETURN data too large: {}", e))?;
                let script = bitcoin::blockdata::script::Builder::new()
                    .push_opcode(bitcoin::blockdata::opcodes::all::OP_RETURN)
                    .push_slice(push_data)
                    .into_script();
                recipients.push((script, Amount::ZERO));
            }
        }
    }

    let selection = OldCoinSelection::new(
        coin_selection
            .cloned()
            .unwrap_or(CoinSelection::BranchAndBound),
        fee_rate,
        &recipients,
        wallet.bdk_wallet(),
    );
    let immature: Vec<_> = wallet
        .list_unspent()
        .into_iter()
        .filter(|utxo| wallet.is_immature(utxo))
        .map(|utxo| utxo.outpoint)
        .collect();
    let tip_height = wallet.tip_height();
    // A SendMax output takes what is left, so no change address is used.
    let change = match &drain_to {
        Some(_) => None,
        None => Some(wallet.next_change_script()),
    };

    let mut builder = wallet.bdk_wallet_mut().build_tx().coin_selection(selection);
    // The selection works out the whole fee. Inputs signal RBF by default.
    builder.fee_rate(FeeRate::ZERO);
    builder.version(1);
    builder.unspendable(immature);
    if let Some(height) = tip_height {
        builder.current_height(height);
    }
    for (script, amount) in recipients {
        builder.add_recipient(script, amount);
    }
    match (&drain_to, &change) {
        (Some(script), _) => {
            builder.drain_to(script.clone());
            builder.drain_wallet();
        }
        (None, Some((_, script))) => {
            builder.drain_to(script.clone());
        }
        (None, None) => {}
    }
    let built = builder.finish();

    // 0.30 took the change address after it had checked the outputs for dust, and kept it
    // taken when the build failed later.
    if let Some((index, _)) = change {
        if !matches!(built, Err(CreateTxError::OutputBelowDustLimit(_))) {
            wallet.use_change_index(index);
        }
    }
    let psbt = built.map_err(|e| match e {
        CreateTxError::CoinSelection(e) => insufficient_funds_message(&e),
        e => format!("{}", e),
    })?;

    let fee = psbt
        .fee()
        .map_err(|_| "BDK could not determine the transaction fee")?
        .to_sat();
    // Every input is the wallet's. Note: for self-transfers (e.g. consolidation), received
    // includes the destination output so total_spent will undercount. See ComposeResult docs.
    let sent = fee
        + psbt
            .unsigned_tx
            .output
            .iter()
            .map(|output| output.value.to_sat())
            .sum::<u64>();
    let received: u64 = psbt
        .unsigned_tx
        .output
        .iter()
        .filter(|output| wallet.is_mine(&output.script_pubkey))
        .map(|output| output.value.to_sat())
        .sum();
    let total_spent = sent.saturating_sub(received);
    let psbt_base64 = general_purpose::STANDARD.encode(psbt.serialize());

    Ok(ComposeResult::Success {
        psbt: psbt_base64,
        fee,
        fee_rate,
        total_spent,
    })
}

fn parse_address(address: &str, network: BdkNetwork) -> Result<bitcoin::ScriptBuf, String> {
    let addr = address
        .parse::<BdkAddress<NetworkUnchecked>>()
        .map_err(|e| format!("Invalid address '{}': {}", address, e))?
        .require_network(network)
        .map_err(|e| format!("Address network mismatch: {}", e))?;
    Ok(addr.script_pubkey())
}

/// Pre-validate outputs before the Electrum sync for fast feedback.
pub(crate) fn validate_outputs(
    outputs: &[ComposeOutput],
    network: BdkNetwork,
) -> Result<(), String> {
    if outputs.is_empty() {
        return Err("At least one output is required".into());
    }
    let has_recipient = outputs.iter().any(|o| {
        matches!(
            o,
            ComposeOutput::Payment { .. } | ComposeOutput::SendMax { .. }
        )
    });
    if !has_recipient {
        return Err("At least one Payment or SendMax output is required".into());
    }

    let mut has_drain = false;
    for output in outputs {
        match output {
            ComposeOutput::Payment {
                address,
                amount_sats,
            } => {
                if *amount_sats == 0 {
                    return Err("Payment amount must be greater than zero".into());
                }
                parse_address(address, network)?;
            }
            ComposeOutput::SendMax { address } => {
                if has_drain {
                    return Err("Only one SendMax output is allowed".into());
                }
                parse_address(address, network)?;
                has_drain = true;
            }
            ComposeOutput::OpReturn { data_hex } => {
                if data_hex.is_empty() {
                    return Err("OP_RETURN data must not be empty".into());
                }
                let data =
                    hex::decode(data_hex).map_err(|e| format!("Invalid OP_RETURN hex: {}", e))?;
                if data.len() > 80 {
                    return Err(format!(
                        "OP_RETURN data exceeds 80-byte standard relay limit ({} bytes)",
                        data.len()
                    ));
                }
            }
        }
    }
    Ok(())
}
