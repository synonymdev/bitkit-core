//! Reverse swaps of the `swap` protocol on Pubky Dispatch (paykit-rs `specs/swap/spec.md`), beside
//! the iroh client.
//!
//! The app talks to the Dispatch through Paykit's bindings, which verify signatures, certificates
//! and deadlines. This module holds what needs the wallet's seed or the chain: a swap's keys, the
//! price and contract checks, and the claim. It reads the swap's `swap.swaps` record as JSON, as the
//! bindings return it, and never writes it: each call answers what the app does next.

use std::path::PathBuf;
use std::str::FromStr;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use bitcoin::absolute::LockTime;
use bitcoin::consensus::encode::{deserialize_hex, serialize, serialize_hex};
use bitcoin::hashes::Hash;
use bitcoin::opcodes::all as op;
use bitcoin::script::Builder;
use bitcoin::secp256k1::{Message, Secp256k1};
use bitcoin::sighash::{EcdsaSighashType, SighashCache};
use bitcoin::transaction::Version;
use bitcoin::{
    Address, Amount, Network, OutPoint, PublicKey, ScriptBuf, Sequence, Transaction, TxIn, TxOut,
    Witness,
};
use electrum_client::ElectrumApi;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use swap_common::onchain::{estimate_spend_fee, extract_preimage, spend_vsize};
use swap_common::timelock::{claim_start_is_safe, CLAIM_ABORT_MARGIN};

use super::client::{
    advancing_lock, chain_tip, electrum, electrum_with_retries, is_refusal, now_unix,
    parse_address, policy, ADVANCING_LOCK,
};
use super::errors::PubkySwapError;
use super::keys::{self, SwapKeys};
use super::store::{self, WipeCount};
use crate::ffi_guard::{lock_or_recover, run_blocking};

const LIGHTNING: &str = "btc-lightning-bolt11";
/// The least an output of the claim holds.
const DUST_SAT: u64 = 546;
/// How far a contract's timeout may be from the tip plus the quote's blocks (swap spec Section 5).
const TIMEOUT_TOLERANCE: u64 = 3;
/// How far a hold invoice's final CLTV delta may exceed the quote's timeout (swap spec Section 5).
const HOLD_SLACK_BLOCKS: u64 = 72;
/// The blocks a quote may give its lockup (swap spec Section 5, Timeout and confirmation bounds).
const TIMEOUT_BLOCKS: std::ops::RangeInclusive<u64> = 72..=288;
/// The one lockup the wallet builds.
const LOCK_PROFILE: &str = "p2wsh";
/// The least blocks a claim has to confirm, from the lockup's confirmation to the abort margin.
const CLAIM_BLOCKS: u64 = 36;
/// From here on the script reads a timeout as a Unix time (BIP 65).
const LOCK_TIME_THRESHOLD: u32 = 500_000_000;

/// A new swap's public values, for the `swap.commit` body. The wallet derives the secrets again
/// from its seed and `owner_ref`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PubkySwapDispatchKeys {
    pub owner_ref: String,
    pub payment_hash_hex: String,
    pub claim_pubkey_hex: String,
}

/// An exact output the claim pays someone else: the record's `paykit.pay_to`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PubkySwapPayTo {
    pub address: String,
    pub amount_sat: u64,
}

/// What a quote costs, for the review screen.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PubkySwapDispatchCost {
    /// What the wallet pays over Lightning.
    pub debit_sat: u64,
    pub service_fee_sat: u64,
    pub provider_onchain_fee_sat: u64,
    pub claim_fee_sat: u64,
    /// What the claim pays the wallet: the lockup less the payee's amount and the claim's fee.
    pub to_wallet_sat: u64,
    /// The three fees together.
    pub total_fee_sat: u64,
    pub valid_until_unix: u64,
}

/// A contract that passed its checks. Write it and `lockup` into the record before paying.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PubkySwapDispatchContract {
    /// The record's `swap_id`.
    pub swap_id: String,
    /// The record's `lockup`, as JSON.
    pub lockup: String,
    /// The hold invoice to pay.
    pub invoice: String,
    pub debit_sat: u64,
    pub payment_hash_hex: String,
    pub timeout_block_height: u32,
}

/// What the app knows about a swap beside its record.
#[derive(Debug, Clone, Default, PartialEq, Eq, uniffi::Record)]
pub struct PubkySwapClaimFacts {
    /// The wallet's Lightning node shows the hold invoice's payment settled.
    pub payment_settled: bool,
    /// The wallet's Lightning node shows that payment failed back.
    pub payment_failed: bool,
    /// The record as read is an upload after a provider loss, or copies of it conflict
    /// (`upload_current` or `divergent` in Paykit's `SwapRecordRead`).
    pub record_in_doubt: bool,
    /// The user answered `NeedsConfirmation` and wants the swap claimed.
    pub user_confirmed: bool,
    /// Another device, or this one before a restore, may have broadcast a claim of this swap that
    /// its record doesn't show (swap spec Section 6, a lost claim).
    pub claim_may_be_lost: bool,
    /// This app holds the swap's Dispatch claim with its own open attempt (swap spec Section 6, One
    /// driver), as a verified answer showed. No first claim goes out without it, also where the
    /// record names its txid already, as another device on the same seed signs the same claim.
    pub claim_held: bool,
    /// This device funded the swap, has written no claim attempt for it, and can't reach its
    /// Dispatch: the claim goes out with its txid in this device's store alone. Write the txid to
    /// the record as soon as the Dispatch answers again.
    pub dispatch_unreachable: bool,
}

/// Where a swap stands, and what the app does.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum PubkySwapDispatchState {
    /// Waiting for the provider's lockup or its confirmations. `funding_txid` is the lockup's
    /// txid once seen, for the record's `observed.funding_txid`.
    AwaitingLockup {
        funding_txid: Option<String>,
        confirmations: u32,
        required: u32,
    },
    /// The claim is signed and saved, and not broadcast. Take the swap's Dispatch claim, write
    /// `txid` to the record's `observed.claim_txid` unless it is there, then call again with
    /// `claim_held` set and the record as read after that.
    CommitClaim { txid: String },
    /// The record can't rule out another claim, also this close to the timeout. Ask the user
    /// whether another device, or this one before a restore, was claiming the swap. Then set
    /// `user_confirmed`, and `claim_may_be_lost` unless the user says none was.
    NeedsConfirmation,
    /// The claim is due, but no server took it this time: call again.
    ClaimPending { txid: String },
    /// The claim is in the mempool.
    ClaimBroadcast { txid: String },
    /// A claim is in a block, of this device or another. It is final at 6 confirmations.
    Claimed {
        txid: String,
        confirmations: u32,
        /// Whether it has an output with the exact address and amount of the `pay_to` passed:
        /// Paykit's `PaidPayee`, else its `PaidOther`. None when no `pay_to` was passed.
        paid_payee: Option<bool>,
        /// The 32-byte `evidence_ref` that closes the swap's Dispatch claim (swap spec Section 6,
        /// `done`): the BLAKE3 hash of the transaction with its witness.
        evidence_ref: Vec<u8>,
    },
    /// The provider took its lockup back. The payment returns, unless a claim made the preimage
    /// public and the provider settled it before. It is final at 6 confirmations.
    Refunded {
        txid: String,
        confirmations: u32,
        /// As for `Claimed`.
        evidence_ref: Vec<u8>,
    },
    /// The Lightning payment failed back, so the lockup is the provider's and this device sends no
    /// claim. One another device sent can still confirm: the payee's attempt has failed only as
    /// swap spec Section 6 (`failed_back`) says.
    PaymentReturned,
    /// Too close to the timeout to reveal the preimage: nothing is claimed and the payment
    /// returns.
    TooLate { timeout_block_height: u32 },
    /// The timeout passed and the chain shows no lockup.
    NoLockup { timeout_block_height: u32 },
}

/// Satoshis as an integer string (swap spec Section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sats(u64);

impl<'de> Deserialize<'de> for Sats {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        text.parse().map(Sats).map_err(serde::de::Error::custom)
    }
}

/// The members read of a `swap.quote` body.
#[derive(Debug, Deserialize)]
struct Quote {
    quote_id: String,
    dir: String,
    from: String,
    to: String,
    amount_sat: Sats,
    service_fee_sat: Sats,
    onchain_fee_sat: Sats,
    total_sat: Sats,
    fee_rate_sat_vb: u64,
    htlc_timeout_blocks: u64,
    required_confirmations: u32,
    lock_profiles: Vec<String>,
    valid_until: u64,
}

/// The members read of a `swap.commit` body.
#[derive(Debug, Deserialize)]
struct Commit {
    quote_id: String,
    lock_profile: String,
    payment_hash: String,
    owner_ref: String,
    claim_pubkey: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Lock {
    address: String,
    script: Option<String>,
}

/// The members read of a `swap.contract` body.
#[derive(Debug, Deserialize)]
struct Contract {
    quote_id: String,
    swap_id: String,
    lock_profile: String,
    onchain_amount_sat: Sats,
    timeout_block_height: u32,
    provider_pubkey: String,
    lock: Lock,
    invoice: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Body<T> {
    body: T,
}

/// A quote frame: its signed message in base64url.
#[derive(Debug, Deserialize)]
struct Frame {
    message: String,
}

/// A Dispatch message as the record keeps it.
#[derive(Debug, Deserialize)]
struct Kept {
    msg: String,
}

#[derive(Debug, Default, Deserialize)]
struct Observed {
    claim_txid: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PayTo {
    address: String,
    amount_sat: Sats,
}

#[derive(Debug, Deserialize)]
struct PaykitLink {
    attempt_id: Option<String>,
    pay_to: Option<PayTo>,
}

/// The members read of a `swap.swaps` record (swap spec Section 6). A null flag reads as unset.
#[derive(Debug, Deserialize)]
struct Record {
    quote: Option<String>,
    commit: Option<Kept>,
    contract: Option<Kept>,
    recovered: Option<bool>,
    uploaded: Option<bool>,
    disputed: Option<bool>,
    failed_back: Option<bool>,
    user_resolved: Option<bool>,
    observed: Option<Observed>,
    paykit: Option<PaykitLink>,
}

fn invalid_json(what: &str, e: impl std::fmt::Display) -> PubkySwapError {
    PubkySwapError::validation(format!("{what}: {e}"))
}

fn unb64_json<T: DeserializeOwned>(what: &str, text: &str) -> Result<T, PubkySwapError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(text)
        .map_err(|e| invalid_json(what, e))?;
    serde_json::from_slice(&bytes).map_err(|e| invalid_json(what, e))
}

impl Record {
    fn parse(json: &str) -> Result<Self, PubkySwapError> {
        serde_json::from_str(json).map_err(|e| PubkySwapError::invalid(format!("record: {e}")))
    }

    fn quote(&self) -> Result<Quote, PubkySwapError> {
        let frame = self
            .quote
            .as_deref()
            .ok_or_else(|| PubkySwapError::invalid("the record holds no quote"))?;
        let frame: Frame = unb64_json("quote frame", frame)?;
        let message: Body<Quote> = unb64_json("quote", &frame.message)?;
        Ok(message.body)
    }

    fn commit(&self) -> Result<Commit, PubkySwapError> {
        let kept = self
            .commit
            .as_ref()
            .ok_or_else(|| PubkySwapError::invalid("the record holds no commit"))?;
        Ok(unb64_json::<Body<Commit>>("commit", &kept.msg)?.body)
    }

    /// Whether another copy of the record may have shown a claim (swap spec Section 9.3).
    fn in_doubt(&self) -> bool {
        [self.recovered, self.uploaded, self.disputed].contains(&Some(true))
    }
}

/// A quote's network, from the identifier it delivers to. Mainnet is refused, as for every swap
/// route: a claim's fee is never bumped yet.
fn network_of(quote: &Quote) -> Result<Network, PubkySwapError> {
    if quote.dir != "reverse" || quote.from != LIGHTNING {
        return Err(PubkySwapError::invalid(
            "Only swaps from Lightning to on-chain are supported.",
        ));
    }
    let network = match quote
        .to
        .strip_prefix("btc-")
        .and_then(|r| r.split_once('-'))
    {
        Some((network, "p2tr" | "p2wpkh" | "p2sh" | "p2pkh")) => match network {
            "bitcoin" => Some(Network::Bitcoin),
            "testnet" => Some(Network::Testnet),
            "signet" => Some(Network::Signet),
            "regtest" => Some(Network::Regtest),
            _ => None,
        },
        _ => None,
    };
    match network {
        Some(Network::Bitcoin) => Err(mainnet()),
        Some(network) => Ok(network),
        None => Err(PubkySwapError::validation(format!(
            "the quote delivers to {}",
            quote.to
        ))),
    }
}

fn mainnet() -> PubkySwapError {
    PubkySwapError::invalid("Swap routes are not available on mainnet yet.")
}

/// Checks a quote's terms: it offers the lockup the wallet builds, its total is its parts, its fees
/// are within the wallet's bound, and its timeout leaves the claim time to confirm without holding
/// the payment too long.
fn check_terms(quote: &Quote, network: Network) -> Result<(), PubkySwapError> {
    if !quote.lock_profiles.iter().any(|p| p == LOCK_PROFILE) {
        return Err(PubkySwapError::validation(
            "the quote offers no p2wsh lockup",
        ));
    }
    let fees = quote
        .service_fee_sat
        .0
        .checked_add(quote.onchain_fee_sat.0)
        .ok_or_else(|| PubkySwapError::validation("the quote's fees overflow"))?;
    if quote.amount_sat.0.checked_add(fees) != Some(quote.total_sat.0) {
        return Err(PubkySwapError::validation(
            "the quote's total is not its amount and fees",
        ));
    }
    let max = u128::from(quote.amount_sat.0) * u128::from(policy(network).max_fee_bps) / 10_000;
    if u128::from(fees) > max {
        return Err(PubkySwapError::validation(format!(
            "the quote's fees are {fees} sat, more than {max}"
        )));
    }
    let blocks = quote.htlc_timeout_blocks;
    let required = policy(network).effective_confirmations(quote.required_confirmations);
    let needed = u64::from(required) + u64::from(CLAIM_ABORT_MARGIN) + CLAIM_BLOCKS;
    if quote.required_confirmations == 0 || !TIMEOUT_BLOCKS.contains(&blocks) || blocks < needed {
        return Err(PubkySwapError::validation(format!(
            "the quote's timeout of {blocks} blocks with {required} confirmations is out of bounds"
        )));
    }
    Ok(())
}

/// The lockup's witness script (swap spec Section 5, `lock`): `swap-common`'s with the preimage's
/// size checked, since no Lightning node takes a longer one.
fn lock_script(
    payment_hash: &[u8; 32],
    claim: &PublicKey,
    refund: &PublicKey,
    timeout: u32,
) -> ScriptBuf {
    Builder::new()
        .push_opcode(op::OP_IF)
        .push_opcode(op::OP_SIZE)
        .push_int(32)
        .push_opcode(op::OP_EQUALVERIFY)
        .push_opcode(op::OP_SHA256)
        .push_slice(payment_hash)
        .push_opcode(op::OP_EQUALVERIFY)
        .push_key(claim)
        .push_opcode(op::OP_CHECKSIG)
        .push_opcode(op::OP_ELSE)
        .push_int(i64::from(timeout))
        .push_opcode(op::OP_CLTV)
        .push_opcode(op::OP_DROP)
        .push_key(refund)
        .push_opcode(op::OP_CHECKSIG)
        .push_opcode(op::OP_ENDIF)
        .into_script()
}

/// Where a claim pays: the payee's exact output, if any, and the rest to the wallet.
struct Outputs {
    payee: Option<(ScriptBuf, u64)>,
    wallet: ScriptBuf,
}

impl Outputs {
    fn new(
        payee: Option<(&str, u64)>,
        wallet: &str,
        network: Network,
    ) -> Result<Self, PubkySwapError> {
        let payee = payee
            .map(|(address, amount)| {
                if amount < DUST_SAT {
                    return Err(PubkySwapError::invalid(format!(
                        "{amount} sat is too little to deliver"
                    )));
                }
                Ok((parse_address(address, network)?.script_pubkey(), amount))
            })
            .transpose()?;
        Ok(Self {
            payee,
            wallet: parse_address(wallet, network)?.script_pubkey(),
        })
    }

    fn vsize(&self, script: &ScriptBuf) -> u64 {
        // A second output adds its amount, its script's length and its script.
        let payee = self
            .payee
            .as_ref()
            .map_or(0, |(script, _)| 9 + script.len() as u64);
        spend_vsize(script, &self.wallet, true) + payee
    }

    /// The claim's fee and what is left for the wallet, never less than dust, so a child can
    /// always spend that output. The fee is at `rate`, or what the lockup leaves for it.
    fn split(
        &self,
        script: &ScriptBuf,
        value: u64,
        rate: u64,
    ) -> Result<(u64, u64), PubkySwapError> {
        let payee = self.payee.as_ref().map_or(0, |(_, amount)| *amount);
        let vsize = self.vsize(script);
        let budget = value
            .checked_sub(payee)
            .and_then(|rest| rest.checked_sub(DUST_SAT))
            .filter(|budget| *budget >= vsize)
            .ok_or_else(|| {
                PubkySwapError::validation(format!(
                    "a lockup of {value} sat leaves no fee for its claim"
                ))
            })?;
        let fee = estimate_spend_fee(rate.max(1), vsize).min(budget);
        Ok((fee, value - payee - fee))
    }

    /// The signed claim. Signatures are deterministic, so the same inputs give the same txid.
    fn claim(
        &self,
        outpoint: OutPoint,
        value: u64,
        script: &ScriptBuf,
        rate: u64,
        keys: &SwapKeys,
    ) -> Result<Transaction, PubkySwapError> {
        let (_, rest) = self.split(script, value, rate)?;
        let output = |script_pubkey: &ScriptBuf, sat| TxOut {
            value: Amount::from_sat(sat),
            script_pubkey: script_pubkey.clone(),
        };
        let mut tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: outpoint,
                script_sig: ScriptBuf::new(),
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                witness: Witness::new(),
            }],
            output: self
                .payee
                .iter()
                .map(|(script, sat)| output(script, *sat))
                .chain([output(&self.wallet, rest)])
                .collect(),
        };
        let sighash = SighashCache::new(&tx)
            .p2wsh_signature_hash(0, script, Amount::from_sat(value), EcdsaSighashType::All)
            .map_err(PubkySwapError::chain)?;
        let signature = bitcoin::ecdsa::Signature {
            signature: Secp256k1::new().sign_ecdsa(
                &Message::from_digest(sighash.to_byte_array()),
                &keys.claim_key,
            ),
            sighash_type: EcdsaSighashType::All,
        };
        let mut witness = Witness::new();
        witness.push(signature.serialize());
        witness.push(keys.preimage);
        witness.push([1u8]);
        witness.push(script.as_bytes());
        tx.input[0].witness = witness;
        Ok(tx)
    }
}

/// A script with the size every lockup's has, to price a claim before its contract.
fn sample_script() -> Result<ScriptBuf, PubkySwapError> {
    let key = bitcoin::secp256k1::SecretKey::from_slice(&[1; 32]).map_err(PubkySwapError::chain)?;
    let key = PublicKey::new(key.public_key(&Secp256k1::new()));
    Ok(lock_script(&[0; 32], &key, &key, 1_000_000))
}

/// Public values of a new swap, from the seed and a fresh random index.
pub fn new_keys(
    mnemonic: &str,
    passphrase: Option<&str>,
) -> Result<PubkySwapDispatchKeys, PubkySwapError> {
    let index = keys::new_index();
    let keys = keys::swap_keys(mnemonic, passphrase, &index)?;
    Ok(PubkySwapDispatchKeys {
        owner_ref: keys::owner_ref(&index),
        payment_hash_hex: hex::encode(keys.payment_hash),
        claim_pubkey_hex: keys.claim_pubkey.to_string(),
    })
}

/// The lockup to ask a quote for, so its claim pays `pay_to` exactly at `fee_rate_sat_vb`.
pub fn lockup_sat(
    pay_to: &PubkySwapPayTo,
    payout_address: &str,
    fee_rate_sat_vb: u64,
    network: Network,
) -> Result<u64, PubkySwapError> {
    if network == Network::Bitcoin {
        return Err(mainnet());
    }
    let payee = Some((pay_to.address.as_str(), pay_to.amount_sat));
    let outputs = Outputs::new(payee, payout_address, network)?;
    let fee = estimate_spend_fee(fee_rate_sat_vb.max(1), outputs.vsize(&sample_script()?));
    pay_to
        .amount_sat
        .checked_add(fee)
        .and_then(|sum| sum.checked_add(DUST_SAT))
        .ok_or_else(|| PubkySwapError::invalid("the amount is too large"))
}

/// Checks a quote's price and that its lockup pays `pay_to` exactly and its claim's fee at the rate
/// the provider quoted.
pub fn check_quote(
    body: &str,
    pay_to: Option<&PubkySwapPayTo>,
    payout_address: &str,
) -> Result<PubkySwapDispatchCost, PubkySwapError> {
    let quote: Quote = serde_json::from_str(body).map_err(|e| invalid_json("quote", e))?;
    let network = network_of(&quote)?;
    check_terms(&quote, network)?;
    let payee = pay_to.map(|to| (to.address.as_str(), to.amount_sat));
    let outputs = Outputs::new(payee, payout_address, network)?;
    let script = sample_script()?;
    let (claim_fee_sat, to_wallet_sat) =
        outputs.split(&script, quote.amount_sat.0, quote.fee_rate_sat_vb)?;
    let wanted = estimate_spend_fee(quote.fee_rate_sat_vb.max(1), outputs.vsize(&script));
    if claim_fee_sat < wanted {
        return Err(PubkySwapError::validation(format!(
            "the lockup leaves {claim_fee_sat} sat for a claim that costs {wanted} at the quoted \
             rate: ask for a larger one"
        )));
    }
    Ok(PubkySwapDispatchCost {
        debit_sat: quote.total_sat.0,
        service_fee_sat: quote.service_fee_sat.0,
        provider_onchain_fee_sat: quote.onchain_fee_sat.0,
        claim_fee_sat,
        to_wallet_sat,
        total_fee_sat: quote.service_fee_sat.0 + quote.onchain_fee_sat.0 + claim_fee_sat,
        valid_until_unix: quote.valid_until,
    })
}

/// The lockup the wallet derives from its own keys and a contract's terms.
struct Lockup {
    script: ScriptBuf,
    address: Address,
    keys: SwapKeys,
}

/// Checks a contract against its quote, its commit and the wallet's own keys, and derives the
/// lockup.
fn derive_lockup(
    quote: &Quote,
    commit: &Commit,
    contract: &Contract,
    network: Network,
    mnemonic: &str,
    passphrase: Option<&str>,
) -> Result<Lockup, PubkySwapError> {
    let refuse = |what: &str| Err(PubkySwapError::validation(what));
    let index = keys::index_from_owner_ref(&commit.owner_ref)
        .ok_or_else(|| PubkySwapError::validation("the commit's owner_ref is not this wallet's"))?;
    let keys = keys::swap_keys(mnemonic, passphrase, &index)?;
    if commit.payment_hash != hex::encode(keys.payment_hash)
        || commit.claim_pubkey.as_deref() != Some(keys.claim_pubkey.to_string().as_str())
    {
        return refuse("the commit's keys are not this wallet's");
    }
    if commit.quote_id != quote.quote_id || contract.quote_id != quote.quote_id {
        return refuse("the quote, commit and contract are not of one swap");
    }
    if commit.lock_profile != LOCK_PROFILE || contract.lock_profile != LOCK_PROFILE {
        return refuse("the contract is not the P2WSH one the wallet claims");
    }
    if contract.onchain_amount_sat != quote.amount_sat {
        return refuse("the contract's lockup is not the quoted amount");
    }
    if contract.timeout_block_height >= LOCK_TIME_THRESHOLD {
        return refuse("the contract's timeout is not a block height");
    }
    let provider = PublicKey::from_str(&contract.provider_pubkey)
        .ok()
        .filter(|key| key.compressed)
        .ok_or_else(|| PubkySwapError::validation("the provider's key is not a compressed one"))?;
    let script = lock_script(
        &keys.payment_hash,
        &keys.claim_pubkey,
        &provider,
        contract.timeout_block_height,
    );
    let address = Address::p2wsh(&script, network);
    if contract.lock.address != address.to_string()
        || contract.lock.script.as_deref() != Some(script.to_hex_string().as_str())
    {
        return refuse("the contract's lock is not the one its terms give");
    }
    Ok(Lockup {
        script,
        address,
        keys,
    })
}

/// Checks a hold invoice against the quote (swap spec Section 5, Checking a contract).
fn check_invoice(
    invoice: &str,
    quote: &Quote,
    network: Network,
    payment_hash: &[u8; 32],
    now_s: u64,
) -> Result<(), PubkySwapError> {
    let refuse = |what: &str| Err(PubkySwapError::validation(format!("hold invoice: {what}")));
    let invoice = lightning_invoice::Bolt11Invoice::from_str(invoice)
        .map_err(|e| PubkySwapError::validation(format!("hold invoice: {e}")))?;
    if invoice.network() != network {
        return refuse("on another network");
    }
    if invoice.payment_hash().as_byte_array() != payment_hash {
        return refuse("locked to another payment hash");
    }
    let total_msat = quote.total_sat.0.checked_mul(1_000);
    if total_msat.is_none() || invoice.amount_milli_satoshis() != total_msat {
        return refuse("asks for another amount than quoted");
    }
    if invoice.min_final_cltv_expiry_delta()
        > quote.htlc_timeout_blocks.saturating_add(HOLD_SLACK_BLOCKS)
    {
        return refuse("holds the payment too long");
    }
    if invoice
        .expires_at()
        .is_some_and(|expiry| expiry.as_secs() <= now_s)
    {
        return refuse("expired");
    }
    Ok(())
}

/// Checks a new contract, given the chain's tip.
fn check_contract_at(
    record: &str,
    contract: &str,
    tip: u32,
    now_s: u64,
    mnemonic: &str,
    passphrase: Option<&str>,
) -> Result<PubkySwapDispatchContract, PubkySwapError> {
    let record = Record::parse(record)?;
    let kept: Kept = serde_json::from_str(contract)
        .map_err(|e| PubkySwapError::invalid(format!("contract: {e}")))?;
    let contract = unb64_json::<Body<Contract>>("contract", &kept.msg)?.body;
    let quote = record.quote()?;
    let network = network_of(&quote)?;
    check_terms(&quote, network)?;
    let commit = record.commit()?;
    let lockup = derive_lockup(&quote, &commit, &contract, network, mnemonic, passphrase)?;
    if uuid::Uuid::parse_str(&contract.swap_id).is_err() {
        return Err(PubkySwapError::validation("the swap id is not a UUID"));
    }
    let timeout = u64::from(contract.timeout_block_height);
    let expected = u64::from(tip).saturating_add(quote.htlc_timeout_blocks);
    if timeout.abs_diff(expected) > TIMEOUT_TOLERANCE {
        return Err(PubkySwapError::validation(format!(
            "the lockup times out at block {timeout}, not about {expected}"
        )));
    }
    let invoice = contract
        .invoice
        .ok_or_else(|| PubkySwapError::validation("the contract has no hold invoice"))?;
    check_invoice(&invoice, &quote, network, &lockup.keys.payment_hash, now_s)?;
    Ok(PubkySwapDispatchContract {
        lockup: serde_json::json!({
            "address": lockup.address.to_string(),
            "lock_profile": LOCK_PROFILE,
            "amount_sat": quote.amount_sat.0.to_string(),
            "timeout_block_height": contract.timeout_block_height,
        })
        .to_string(),
        swap_id: contract.swap_id,
        invoice,
        debit_sat: quote.total_sat.0,
        payment_hash_hex: commit.payment_hash,
        timeout_block_height: contract.timeout_block_height,
    })
}

/// Checks a new contract against the record's quote and commit, the wallet's keys and the chain.
pub async fn check_contract(
    record: String,
    contract: String,
    electrum_url: String,
    mnemonic: String,
    passphrase: Option<String>,
) -> Result<PubkySwapDispatchContract, PubkySwapError> {
    run_blocking(
        "swap contract",
        move || {
            let tip = chain_tip(&electrum_url)?;
            let passphrase = passphrase.as_deref();
            check_contract_at(&record, &contract, tip, now_unix(), &mnemonic, passphrase)
        },
        PubkySwapError::chain,
    )
    .await
}

/// This device's claim of a swap, kept so it is known after a crash whether it was ever sent. Its
/// transaction holds the preimage, so it has no `Debug`.
#[derive(Serialize, Deserialize)]
struct SavedClaim {
    txid: String,
    tx_hex: String,
    /// Set before this device first broadcasts a claim of the swap, and kept for a rebuilt one:
    /// the preimage may be public.
    published: bool,
    /// The record named a claim this device doesn't know when this one was signed. It stays so once
    /// this one's txid has replaced that in the record.
    other_claim: bool,
    /// The txids of claims this device signed before this one and never sent, one of which the
    /// record may still name.
    unsent: Vec<String>,
}

impl SavedClaim {
    /// The payment hash names the file: it is the wallet's own value, never the provider's.
    fn path(payment_hash: &[u8; 32]) -> Result<PathBuf, PubkySwapError> {
        let name = format!("{}.json", hex::encode(payment_hash));
        Ok(store::dir()?.join("dispatch").join(name))
    }

    fn load(payment_hash: &[u8; 32]) -> Result<Option<Self>, PubkySwapError> {
        match std::fs::read(Self::path(payment_hash)?) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Saves it, unless the wallet was wiped since the advance `started`: then nothing is kept and
    /// the advance goes on, so a claim that may go out still does.
    fn save(&self, payment_hash: &[u8; 32], started: WipeCount) -> Result<(), PubkySwapError> {
        let (path, bytes) = (Self::path(payment_hash)?, serde_json::to_vec(self)?);
        started.or_wiped(store::write(&path, &bytes, started))
    }

    /// Whether `txid` is a claim this device signed and knows it never sent.
    fn never_sent(&self, txid: &String) -> bool {
        !self.published && (self.txid == *txid || self.unsent.contains(txid))
    }

    fn spends(&self, outpoint: OutPoint) -> bool {
        deserialize_hex::<Transaction>(&self.tx_hex)
            .is_ok_and(|tx| tx.input.iter().any(|i| i.previous_output == outpoint))
    }

    /// Whether the claim pays `payee`, whatever address of the wallet takes the rest.
    fn pays(&self, payee: Option<&(ScriptBuf, u64)>) -> bool {
        deserialize_hex::<Transaction>(&self.tx_hex).is_ok_and(|tx| match payee {
            None => tx.output.len() == 1,
            Some((script, sat)) => {
                tx.output.len() == 2
                    && tx.output[0].script_pubkey == *script
                    && tx.output[0].value.to_sat() == *sat
            }
        })
    }
}

/// The terms the chain is checked against.
struct Terms<'a> {
    lockup_spk: &'a ScriptBuf,
    min_sat: u64,
    payment_hash: &'a [u8; 32],
    timeout: u32,
    required: u32,
    /// The payee's output as the app verified it.
    pay_to: Option<(ScriptBuf, u64)>,
}

/// What decides whether the wallet may claim, beside the chain.
#[derive(Debug, Clone, Copy, Default)]
struct Standing {
    /// This device sent a claim: it never stops, and it waits for nothing.
    sent_here: bool,
    /// The record names a claim this device doesn't know, or did when it signed its own.
    other_claim: bool,
    /// The preimage may be public otherwise: the window no longer matters.
    preimage_public: bool,
    failed_back: bool,
    needs_confirmation: bool,
}

#[derive(Debug, PartialEq)]
enum Next {
    Report(PubkySwapDispatchState),
    Claim { outpoint: OutPoint, value: u64 },
}

fn next(terms: &Terms, standing: Standing, tip: u32, history: &[(i32, Transaction)]) -> Next {
    use PubkySwapDispatchState as State;
    let confirmations_at = |height: i32| match u32::try_from(height) {
        Ok(height) if height > 0 => tip.saturating_sub(height) + 1,
        _ => 0,
    };
    let timeout_block_height = terms.timeout;
    let lockups = history.iter().filter_map(|(height, tx)| {
        let (vout, output) = tx.output.iter().enumerate().find(|(_, out)| {
            out.script_pubkey == *terms.lockup_spk && out.value.to_sat() >= terms.min_sat
        })?;
        let outpoint = OutPoint::new(tx.compute_txid(), u32::try_from(vout).ok()?);
        Some((outpoint, output.value.to_sat(), confirmations_at(*height)))
    });
    // The first one in a block, wherever the server lists it.
    let lockup = lockups.min_by_key(|(_, _, confirmations)| *confirmations == 0);
    let Some((outpoint, value, confirmations)) = lockup else {
        return Next::Report(if tip >= terms.timeout {
            State::NoLockup {
                timeout_block_height,
            }
        } else {
            State::AwaitingLockup {
                funding_txid: None,
                confirmations: 0,
                required: terms.required,
            }
        });
    };
    let spend = history
        .iter()
        .find(|(_, tx)| tx.input.iter().any(|i| i.previous_output == outpoint));
    if let Some((height, tx)) = spend {
        let txid = tx.compute_txid().to_string();
        let confirmations = confirmations_at(*height);
        let evidence_ref = blake3::hash(&serialize(tx)).as_bytes().to_vec();
        // Only a claim's witness holds the preimage.
        return Next::Report(match extract_preimage(tx, &outpoint, terms.payment_hash) {
            None => State::Refunded {
                txid,
                confirmations,
                evidence_ref,
            },
            Some(_) if confirmations == 0 => State::ClaimBroadcast { txid },
            Some(_) => State::Claimed {
                txid,
                confirmations,
                paid_payee: terms.pay_to.as_ref().map(|(script, sat)| {
                    let mut outputs = tx.output.iter();
                    outputs.any(|o| o.script_pubkey == *script && o.value.to_sat() == *sat)
                }),
                evidence_ref,
            },
        });
    }
    // A claim this device sent can still confirm, so it goes on also after the payment failed back:
    // answering `PaymentReturned` could have the payee paid twice.
    if !standing.sent_here {
        if standing.failed_back {
            return Next::Report(State::PaymentReturned);
        }
        if !standing.preimage_public && !claim_start_is_safe(tip, terms.timeout) {
            // The user may know of a claim the record lost, which lifts the window.
            if standing.needs_confirmation {
                return Next::Report(State::NeedsConfirmation);
            }
            return Next::Report(State::TooLate {
                timeout_block_height,
            });
        }
        if confirmations < terms.required {
            return Next::Report(State::AwaitingLockup {
                funding_txid: Some(outpoint.txid.to_string()),
                confirmations,
                required: terms.required,
            });
        }
        if standing.needs_confirmation {
            return Next::Report(State::NeedsConfirmation);
        }
    }
    Next::Claim { outpoint, value }
}

/// Where the claim pays (swap spec Section 6, `paykit`): the payee's exact output, its address and
/// amount as the app verified them, or the wallet for a swap that pays no attempt or that the user resolved.
fn payee_of<'a>(
    record: &'a Record,
    verified: Option<&PubkySwapPayTo>,
    network: Network,
) -> Result<Option<(&'a str, u64)>, PubkySwapError> {
    let link = record
        .paykit
        .as_ref()
        .filter(|link| link.attempt_id.is_some() && record.user_resolved != Some(true));
    let Some(link) = link else {
        return Ok(None);
    };
    let pay_to = link
        .pay_to
        .as_ref()
        .ok_or_else(|| PubkySwapError::validation("the record names no output for its payee"))?;
    let script = |address: &str| parse_address(address, network).map(|a| a.script_pubkey());
    let same = match verified {
        Some(to) if to.amount_sat == pay_to.amount_sat.0 => {
            script(&to.address)? == script(&pay_to.address)?
        }
        _ => false,
    };
    if !same {
        return Err(PubkySwapError::validation(
            "the record's output is not the payee's verified one",
        ));
    }
    Ok(Some((&pay_to.address, pay_to.amount_sat.0)))
}

fn standing_of(
    record: &Record,
    facts: &PubkySwapClaimFacts,
    saved: Option<&SavedClaim>,
) -> Standing {
    let recorded = record.observed.as_ref().and_then(|o| o.claim_txid.as_ref());
    // A txid in the record counts as sent, unless this device signed it and never sent it.
    let other_claim = saved.is_some_and(|saved| saved.other_claim)
        || recorded.is_some_and(|txid| !saved.is_some_and(|saved| saved.never_sent(txid)));
    Standing {
        sent_here: saved.is_some_and(|saved| saved.published),
        other_claim,
        preimage_public: other_claim || facts.payment_settled || facts.claim_may_be_lost,
        failed_back: facts.payment_failed || record.failed_back == Some(true),
        needs_confirmation: (record.in_doubt() || facts.record_in_doubt) && !facts.user_confirmed,
    }
}

/// Send the saved claim once. It is saved as published before it goes out, and only a server's
/// refusal of the very first attempt proves that the preimage never left.
fn publish(
    saved: &mut SavedClaim,
    payment_hash: &[u8; 32],
    electrum_url: &str,
    started: WipeCount,
) -> Result<PubkySwapDispatchState, PubkySwapError> {
    let txid = saved.txid.clone();
    let claim: Transaction = deserialize_hex(&saved.tx_hex).map_err(PubkySwapError::storage)?;
    let sender = match electrum_with_retries(electrum_url, 0) {
        Ok(sender) => sender,
        Err(e) => {
            log::warn!("pubky swaps: no Electrum connection for the claim, retrying: {e}");
            return Ok(PubkySwapDispatchState::ClaimPending { txid });
        }
    };
    let first_attempt = !saved.published;
    if first_attempt {
        saved.published = true;
        saved.save(payment_hash, started)?;
    }
    match sender.transaction_broadcast(&claim) {
        Ok(_) => Ok(PubkySwapDispatchState::ClaimBroadcast { txid }),
        Err(e) => {
            log::warn!("pubky swaps: claim broadcast failed, retrying on the next advance: {e}");
            if first_attempt && is_refusal(&e) {
                saved.published = false;
                saved.save(payment_hash, started)?;
            }
            Ok(PubkySwapDispatchState::ClaimPending { txid })
        }
    }
}

/// What [`advance`] works on.
pub struct AdvanceRequest {
    pub record: String,
    pub facts: PubkySwapClaimFacts,
    pub pay_to: Option<PubkySwapPayTo>,
    pub payout_address: String,
    pub electrum_url: String,
    pub mnemonic: String,
    pub bip39_passphrase: Option<String>,
}

fn advance_blocking(
    request: &AdvanceRequest,
    started: WipeCount,
) -> Result<PubkySwapDispatchState, PubkySwapError> {
    let record = Record::parse(&request.record)?;
    let quote = record.quote()?;
    let network = network_of(&quote)?;
    let kept = record
        .contract
        .as_ref()
        .ok_or_else(|| PubkySwapError::invalid("the record holds no contract"))?;
    let contract = unb64_json::<Body<Contract>>("contract", &kept.msg)?.body;
    let lockup = derive_lockup(
        &quote,
        &record.commit()?,
        &contract,
        network,
        &request.mnemonic,
        request.bip39_passphrase.as_deref(),
    )?;
    let payment_hash = lockup.keys.payment_hash;
    // Two overlapping calls would both save and send a claim.
    let lock = advancing_lock(&hex::encode(payment_hash));
    let _advancing = lock_or_recover(&lock, ADVANCING_LOCK);
    let saved = SavedClaim::load(&payment_hash)?;

    let lockup_spk = lockup.address.script_pubkey();
    let electrum = electrum(&request.electrum_url)?;
    let tip =
        u32::try_from(electrum.block_headers_subscribe()?.height).map_err(PubkySwapError::chain)?;
    let mut history = vec![];
    for item in electrum.script_get_history(&lockup_spk)? {
        history.push((item.height, electrum.transaction_get(&item.tx_hash)?));
    }
    let terms = Terms {
        lockup_spk: &lockup_spk,
        min_sat: contract.onchain_amount_sat.0,
        payment_hash: &payment_hash,
        timeout: contract.timeout_block_height,
        required: policy(network).effective_confirmations(quote.required_confirmations),
        pay_to: match &request.pay_to {
            Some(to) => Some((
                parse_address(&to.address, network)?.script_pubkey(),
                to.amount_sat,
            )),
            None => None,
        },
    };
    let standing = standing_of(&record, &request.facts, saved.as_ref());
    let (outpoint, value) = match next(&terms, standing, tip, &history) {
        // One of the two is wrong, and giving up a settled swap would lose its money.
        Next::Report(PubkySwapDispatchState::PaymentReturned) if request.facts.payment_settled => {
            return Err(PubkySwapError::invalid(
                "The payment can't have both settled and failed back.",
            ))
        }
        Next::Report(state) => return Ok(state),
        Next::Claim { outpoint, value } => (outpoint, value),
    };

    // A sent claim stays the same while its lockup does. So does an unsent one that still pays the
    // same payee: the record may name it already, and the app may pass a new address of its own.
    let mut claim = match saved {
        Some(saved) if saved.published && saved.spends(outpoint) => saved,
        saved => {
            let payee = payee_of(&record, request.pay_to.as_ref(), network)?;
            let outputs = Outputs::new(payee, &request.payout_address, network)?;
            match saved {
                Some(mut saved) if saved.spends(outpoint) && saved.pays(outputs.payee.as_ref()) => {
                    // Kept before the app writes this claim's txid over the other one's.
                    if standing.other_claim && !saved.other_claim {
                        saved.other_claim = true;
                        saved.save(&payment_hash, started)?;
                    }
                    saved
                }
                saved => {
                    let rate = quote.fee_rate_sat_vb;
                    let tx = outputs.claim(outpoint, value, &lockup.script, rate, &lockup.keys)?;
                    let claim = SavedClaim {
                        txid: tx.compute_txid().to_string(),
                        tx_hex: serialize_hex(&tx),
                        published: standing.sent_here,
                        other_claim: standing.other_claim,
                        unsent: saved.map_or_else(Vec::new, |mut saved| {
                            saved.unsent.push(saved.txid);
                            saved.unsent
                        }),
                    };
                    claim.save(&payment_hash, started)?;
                    claim
                }
            }
        }
    };
    let recorded = record.observed.as_ref().and_then(|o| o.claim_txid.as_ref());
    let committed = request.facts.claim_held && recorded == Some(&claim.txid);
    if !claim.published && !committed && !request.facts.dispatch_unreachable {
        // No record may name a claim that a wipe kept from being saved. It was never sent.
        started.check()?;
        return Ok(PubkySwapDispatchState::CommitClaim { txid: claim.txid });
    }
    publish(&mut claim, &payment_hash, &request.electrum_url, started)
}

/// Finds a swap's lockup and claims it: first signs and saves the claim, then sends it once the
/// record names it.
pub async fn advance(
    request: AdvanceRequest,
    started: WipeCount,
) -> Result<PubkySwapDispatchState, PubkySwapError> {
    run_blocking(
        "swap advance",
        move || advance_blocking(&request, started),
        PubkySwapError::chain,
    )
    .await
}

/// Fails when a wipe deleted the claim that `state` asks the app to record, also when a later call
/// signed another in its place: one the saved claim doesn't know would count as sent once recorded.
/// The runtime may be done with an advance of `record` long before the app's call gets its result.
pub(crate) fn check_kept(
    record: &str,
    state: &PubkySwapDispatchState,
    started: WipeCount,
) -> Result<(), PubkySwapError> {
    let PubkySwapDispatchState::CommitClaim { txid } = state else {
        return Ok(());
    };
    // The advance checked that it is the wallet's own, in the form its file is named by.
    let name = format!("{}.json", Record::parse(record)?.commit()?.payment_hash);
    let bytes = store::read_kept(&store::dir()?.join("dispatch").join(name), started)?;
    let saved: SavedClaim = serde_json::from_slice(&bytes)?;
    if saved.txid == *txid || saved.unsent.contains(txid) {
        Ok(())
    } else {
        Err(PubkySwapError::storage("the swap's claim was replaced"))
    }
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
pub(crate) mod tests;
