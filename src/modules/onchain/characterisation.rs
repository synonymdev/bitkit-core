//! What this module answers for a given chain, recorded as text under `characterisation/fixtures`.
//!
//! The fixtures were written by the code that ran on `bdk` 0.30, and the port to `bdk_wallet`
//! has to give the same text. Every test goes through the calls the apps use, against a
//! scripted Electrum server, and reads PSBTs and transactions with `bitcoin` 0.32 alone.
//!
//! `ONCHAIN_RECORD_FIXTURES=1 cargo test --lib modules::onchain::characterisation` writes the
//! fixtures again. Only do that to record an intended change.

mod fake_electrum;
mod regtest;

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose, Engine as _};
use bitcoin::bip32::{DerivationPath, Xpriv, Xpub};
use bitcoin::key::TapTweak;
use bitcoin::psbt::Psbt;
use bitcoin::secp256k1::{All, Secp256k1};
use bitcoin::{Address, CompressedPublicKey, OutPoint, ScriptBuf, Transaction, TxOut, Txid};
use miniscript::psbt::PsbtExt;

use self::fake_electrum::FakeElectrum;
use super::{
    compose_transaction, get_account_info, get_transaction_detail, get_transaction_history,
    start_watcher, stop_watcher, AccountInfoError, AccountType, BitcoinAddressValidator,
    CoinSelection, ComposeOutput, ComposeParams, ComposeResult, EventListener, Network, SweepError,
    WalletParams, WatcherEvent, WatcherParams,
};
use crate::modules::activity::Activity;

/// BIP 39's second test vector.
const MNEMONIC: &str =
    "legal winner thank year wave sausage worth useful legal winner thank yellow";

const KINDS: [AccountType; 4] = [
    AccountType::Legacy,
    AccountType::WrappedSegwit,
    AccountType::NativeSegwit,
    AccountType::Taproot,
];

fn kind_name(kind: AccountType) -> &'static str {
    match kind {
        AccountType::Legacy => "legacy",
        AccountType::WrappedSegwit => "wrapped_segwit",
        AccountType::NativeSegwit => "native_segwit",
        AccountType::Taproot => "taproot",
    }
}

fn purpose(kind: AccountType) -> u32 {
    match kind {
        AccountType::Legacy => 44,
        AccountType::WrappedSegwit => 49,
        AccountType::NativeSegwit => 84,
        AccountType::Taproot => 86,
    }
}

/// Compares `actual` with the stored fixture, or stores it when recording.
fn check(name: &str, actual: &str) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/modules/onchain/characterisation/fixtures")
        .join(format!("{name}.txt"));
    if std::env::var("ONCHAIN_RECORD_FIXTURES").is_ok() {
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("fixture {} is missing: {e}", path.display()));
    if expected != actual {
        let line = expected
            .lines()
            .zip(actual.lines())
            .position(|(a, b)| a != b)
            .unwrap_or_else(|| expected.lines().count().min(actual.lines().count()));
        panic!(
            "{name} differs from its fixture at line {}:\n  fixture: {:?}\n  now:     {:?}\n\nnow in full:\n{actual}",
            line + 1,
            expected.lines().nth(line),
            actual.lines().nth(line),
        );
    }
}

/// The keys of [`MNEMONIC`] on regtest, derived with `bitcoin` 0.32 only.
struct Keys {
    secp: Secp256k1<All>,
    master: Xpriv,
}

impl Keys {
    fn new() -> Self {
        Self::of(MNEMONIC)
    }

    fn of(mnemonic: &str) -> Self {
        let seed = bip39::Mnemonic::parse(mnemonic).unwrap().to_seed("");
        Self {
            secp: Secp256k1::new(),
            master: Xpriv::new_master(bitcoin::Network::Regtest, &seed).unwrap(),
        }
    }

    fn fingerprint(&self) -> String {
        self.master.fingerprint(&self.secp).to_string()
    }

    fn key(&self, path: &str) -> CompressedPublicKey {
        let path = DerivationPath::from_str(path).unwrap();
        let child = self.master.derive_priv(&self.secp, &path).unwrap();
        CompressedPublicKey::from_private_key(&self.secp, &child.to_priv()).unwrap()
    }

    fn account_xpub(&self, kind: AccountType, account: u32) -> String {
        let path =
            DerivationPath::from_str(&format!("m/{}'/1'/{account}'", purpose(kind))).unwrap();
        let child = self.master.derive_priv(&self.secp, &path).unwrap();
        Xpub::from_priv(&self.secp, &child).to_string()
    }

    fn script_of(&self, kind: AccountType, key: CompressedPublicKey) -> ScriptBuf {
        match kind {
            AccountType::Legacy => ScriptBuf::new_p2pkh(&key.pubkey_hash()),
            AccountType::WrappedSegwit => {
                ScriptBuf::new_p2sh(&ScriptBuf::new_p2wpkh(&key.wpubkey_hash()).script_hash())
            }
            AccountType::NativeSegwit => ScriptBuf::new_p2wpkh(&key.wpubkey_hash()),
            AccountType::Taproot => {
                let (output_key, _) = key.0.x_only_public_key().0.tap_tweak(&self.secp, None);
                ScriptBuf::new_p2tr_tweaked(output_key)
            }
        }
    }

    /// The script of `m/purpose'/1'/account'/chain/index`.
    fn script(&self, kind: AccountType, account: u32, chain: u32, index: u32) -> ScriptBuf {
        let path = format!("m/{}'/1'/{account}'/{chain}/{index}", purpose(kind));
        self.script_of(kind, self.key(&path))
    }

    fn address(&self, kind: AccountType, account: u32, chain: u32, index: u32) -> String {
        address_of(&self.script(kind, account, chain, index))
    }
}

fn address_of(script: &ScriptBuf) -> String {
    Address::from_script(script, bitcoin::Network::Regtest)
        .unwrap()
        .to_string()
}

/// Account 5 of every type belongs to nobody a test watches.
fn foreign(keys: &Keys, kind: AccountType, index: u32) -> ScriptBuf {
    keys.script(kind, 5, 0, index)
}

/// One account with a history, on a chain 300 blocks high.
struct Funded {
    server: FakeElectrum,
    keys: Keys,
    kind: AccountType,
    txids: BTreeMap<&'static str, Txid>,
}

impl Funded {
    fn ext(&self, index: u32) -> ScriptBuf {
        self.keys.script(self.kind, 0, 0, index)
    }

    fn int(&self, index: u32) -> ScriptBuf {
        self.keys.script(self.kind, 0, 1, index)
    }

    fn wallet(&self, fingerprint: bool) -> WalletParams {
        WalletParams {
            extended_key: self.keys.account_xpub(self.kind, 0),
            electrum_url: self.server.url(),
            fingerprint: fingerprint.then(|| self.keys.fingerprint()),
            network: Some(Network::Regtest),
            account_type: Some(self.kind),
        }
    }
}

/// The account every type gets:
///
/// | coin | sats | where | height |
/// |---|---|---|---|
/// | g | 20,000 | external 2 | 50 |
/// | a | 100,000 | external 0 | 101 |
/// | b | 60,000 | external 3, output 0 of 2 | 103 |
/// | c | 45,000 | internal 1, change of a payment of 30,000 | 105 |
/// | j | 24,000 | external 6, a transfer to itself | 110 |
/// | f | 40,000 | external 8, coinbase | 200, 100 blocks under the tip |
/// | e | 50,000 | external 7, coinbase | 201, 99 blocks under the tip |
/// | d | 30,000 | external 5 | mempool |
fn funded(kind: AccountType) -> Funded {
    let server = FakeElectrum::start(300);
    let keys = Keys::new();
    let mut account = Funded {
        server,
        keys,
        kind,
        txids: BTreeMap::new(),
    };
    let other = foreign(&account.keys, AccountType::NativeSegwit, 0);
    let server = &account.server;

    let g = server.confirm_at(50, &server.payment(&[(account.ext(2), 20_000)]));
    let h = server.confirm_at(60, &server.payment(&[(account.ext(1), 80_000)]));
    let i = server.confirm_at(70, &server.payment(&[(account.ext(4), 25_000)]));
    let a = server.confirm_at(101, &server.payment(&[(account.ext(0), 100_000)]));
    let b = server.confirm_at(
        103,
        &server.payment(&[(account.ext(3), 60_000), (other.clone(), 7_000)]),
    );
    let sent = server.confirm_at(
        105,
        &FakeElectrum::tx(
            &[OutPoint::new(h, 0)],
            &[(other, 30_000), (account.int(1), 45_000)],
        ),
    );
    let to_self = server.confirm_at(
        110,
        &FakeElectrum::tx(&[OutPoint::new(i, 0)], &[(account.ext(6), 24_000)]),
    );
    let f = server.confirm_at(
        200,
        &FakeElectrum::coinbase(&[(account.ext(8), 40_000)], 200),
    );
    let e = server.confirm_at(
        201,
        &FakeElectrum::coinbase(&[(account.ext(7), 50_000)], 201),
    );
    let d = server.to_mempool(&server.payment(&[(account.ext(5), 30_000)]));

    account.txids = BTreeMap::from([
        ("a", a),
        ("b", b),
        ("d", d),
        ("e", e),
        ("f", f),
        ("g", g),
        ("h", h),
        ("i", i),
        ("sent", sent),
        ("to_self", to_self),
    ]);
    account
}

// ---------------------------------------------------------------------------------------------
// Reading PSBTs and transactions
// ---------------------------------------------------------------------------------------------

fn decode_psbt(base64: &str) -> Psbt {
    Psbt::deserialize(&general_purpose::STANDARD.decode(base64).unwrap()).unwrap()
}

/// Every field of a PSBT as text. Inputs and outputs are sorted, since the builder shuffles
/// them.
fn describe_psbt(psbt: &Psbt) -> String {
    let tx = &psbt.unsigned_tx;
    let mut text = format!(
        "  version {} locktime {} xpubs {} proprietary {} unknown {}\n",
        tx.version.0,
        tx.lock_time.to_consensus_u32(),
        psbt.xpub.len(),
        psbt.proprietary.len(),
        psbt.unknown.len(),
    );

    let mut inputs = Vec::new();
    for (txin, input) in tx.input.iter().zip(&psbt.inputs) {
        let mut lines = vec![format!(
            "  input {} sequence {:#x}",
            txin.previous_output, txin.sequence.0
        )];
        if let Some(utxo) = &input.witness_utxo {
            lines.push(format!(
                "    witness_utxo {} {}",
                utxo.value.to_sat(),
                utxo.script_pubkey.to_hex_string()
            ));
        }
        if let Some(prev) = &input.non_witness_utxo {
            lines.push(format!(
                "    non_witness_utxo {} ({} bytes)",
                prev.compute_txid(),
                bitcoin::consensus::serialize(prev).len()
            ));
        }
        if let Some(sighash) = &input.sighash_type {
            lines.push(format!("    sighash_type {sighash}"));
        }
        if let Some(script) = &input.redeem_script {
            lines.push(format!("    redeem_script {}", script.to_hex_string()));
        }
        if let Some(script) = &input.witness_script {
            lines.push(format!("    witness_script {}", script.to_hex_string()));
        }
        for (key, (fingerprint, path)) in &input.bip32_derivation {
            lines.push(format!("    bip32_derivation {key} [{fingerprint}/{path}]"));
        }
        if let Some(key) = &input.tap_internal_key {
            lines.push(format!("    tap_internal_key {key}"));
        }
        if let Some(root) = &input.tap_merkle_root {
            lines.push(format!("    tap_merkle_root {root}"));
        }
        for (key, (leaves, (fingerprint, path))) in &input.tap_key_origins {
            lines.push(format!(
                "    tap_key_origin {key} leaves {} [{fingerprint}/{path}]",
                leaves.len()
            ));
        }
        lines.push(format!(
            "    partial_sigs {} tap_key_sig {} tap_script_sigs {} tap_scripts {} final_script_sig {} final_script_witness {} other {}",
            input.partial_sigs.len(),
            input.tap_key_sig.is_some(),
            input.tap_script_sigs.len(),
            input.tap_scripts.len(),
            input.final_script_sig.is_some(),
            input.final_script_witness.is_some(),
            input.ripemd160_preimages.len()
                + input.sha256_preimages.len()
                + input.hash160_preimages.len()
                + input.hash256_preimages.len()
                + input.proprietary.len()
                + input.unknown.len(),
        ));
        inputs.push(lines.join("\n"));
    }
    inputs.sort();

    let mut outputs = Vec::new();
    for (txout, output) in tx.output.iter().zip(&psbt.outputs) {
        let mut lines = vec![format!(
            "  output {} {}",
            txout.value.to_sat(),
            txout.script_pubkey.to_hex_string()
        )];
        if let Some(script) = &output.redeem_script {
            lines.push(format!("    redeem_script {}", script.to_hex_string()));
        }
        if let Some(script) = &output.witness_script {
            lines.push(format!("    witness_script {}", script.to_hex_string()));
        }
        for (key, (fingerprint, path)) in &output.bip32_derivation {
            lines.push(format!("    bip32_derivation {key} [{fingerprint}/{path}]"));
        }
        if let Some(key) = &output.tap_internal_key {
            lines.push(format!("    tap_internal_key {key}"));
        }
        for (key, (leaves, (fingerprint, path))) in &output.tap_key_origins {
            lines.push(format!(
                "    tap_key_origin {key} leaves {} [{fingerprint}/{path}]",
                leaves.len()
            ));
        }
        if output.tap_tree.is_some() || !output.proprietary.is_empty() || !output.unknown.is_empty()
        {
            lines.push("    other fields".to_string());
        }
        outputs.push(lines.join("\n"));
    }
    outputs.sort();

    text.push_str(&inputs.join("\n"));
    text.push('\n');
    text.push_str(&outputs.join("\n"));
    text.push('\n');
    text
}

/// The coins a PSBT's inputs spend, from the fields a signer reads.
fn psbt_prevouts(psbt: &Psbt) -> Vec<TxOut> {
    psbt.unsigned_tx
        .input
        .iter()
        .zip(&psbt.inputs)
        .map(
            |(txin, input)| match (&input.witness_utxo, &input.non_witness_utxo) {
                (Some(utxo), _) => utxo.clone(),
                (None, Some(prev)) => prev.output[txin.previous_output.vout as usize].clone(),
                (None, None) => panic!("input {} names no coin", txin.previous_output),
            },
        )
        .collect()
}

/// Checks every input's script and signatures against the coins it spends.
fn verify_transaction(tx: &Transaction, prevouts: &[TxOut]) {
    let secp = Secp256k1::new();
    assert_eq!(tx.input.len(), prevouts.len());
    for (index, (txin, prevout)) in tx.input.iter().zip(prevouts).enumerate() {
        let interpreter = miniscript::interpreter::Interpreter::from_txdata(
            &prevout.script_pubkey,
            &txin.script_sig,
            &txin.witness,
            txin.sequence,
            tx.lock_time,
        )
        .unwrap_or_else(|e| panic!("input {index} does not satisfy its script: {e}"));
        let all = bitcoin::sighash::Prevouts::All(prevouts);
        for step in interpreter.iter(&secp, tx, index, &all) {
            step.unwrap_or_else(|e| panic!("input {index} has a bad signature: {e}"));
        }
    }
}

/// Signs a composed PSBT as a hardware wallet would, by the key origins in it alone, and
/// returns the weight of the signed transaction.
fn sign_by_key_origins(keys: &Keys, psbt: &Psbt) -> u64 {
    let mut psbt = psbt.clone();
    let prevouts = psbt_prevouts(&psbt);
    psbt.sign(&keys.master, &keys.secp)
        .unwrap_or_else(|(_, errors)| panic!("signing by key origin failed: {errors:?}"));
    psbt.finalize_mut(&keys.secp)
        .unwrap_or_else(|errors| panic!("finalizing failed: {errors:?}"));
    let tx = psbt.extract_tx_unchecked_fee_rate();
    verify_transaction(&tx, &prevouts);
    tx.weight().to_wu()
}

fn describe_compose(keys: &Keys, results: &[ComposeResult], signable: bool) -> String {
    let mut text = String::new();
    for result in results {
        match result {
            ComposeResult::Success {
                psbt,
                fee,
                fee_rate,
                total_spent,
            } => {
                let decoded = decode_psbt(psbt);
                text.push_str(&format!(
                    " fee {fee} fee_rate {fee_rate} total_spent {total_spent}\n"
                ));
                text.push_str(&describe_psbt(&decoded));
                let paid: u64 = psbt_prevouts(&decoded)
                    .iter()
                    .map(|o| o.value.to_sat())
                    .sum();
                let out: u64 = decoded
                    .unsigned_tx
                    .output
                    .iter()
                    .map(|o| o.value.to_sat())
                    .sum();
                assert_eq!(
                    paid - out,
                    *fee,
                    "the fee is what the inputs do not pay out"
                );
                if signable {
                    let weight = sign_by_key_origins(keys, &decoded);
                    // A signature is 71 or 72 bytes, so the weight is not in the fixture.
                    assert!(
                        (*fee as f64) * 4.0 >= (*fee_rate as f64) * (weight as f64) - 4.0,
                        "fee {fee} is under {fee_rate} sat/vB for {weight} wu"
                    );
                }
            }
            ComposeResult::Error { error } => text.push_str(&format!(" error: {error}\n")),
        }
    }
    text
}

async fn compose(
    wallet: WalletParams,
    outputs: Vec<ComposeOutput>,
    fee_rates: &[f32],
    coin_selection: Option<CoinSelection>,
) -> Vec<ComposeResult> {
    compose_transaction(ComposeParams {
        wallet,
        outputs,
        fee_rates: fee_rates.to_vec(),
        coin_selection,
    })
    .await
}

fn pay(script: &ScriptBuf, sats: u64) -> ComposeOutput {
    ComposeOutput::Payment {
        address: address_of(script),
        amount_sats: sats,
    }
}

fn send_max(script: &ScriptBuf) -> ComposeOutput {
    ComposeOutput::SendMax {
        address: address_of(script),
    }
}

// ---------------------------------------------------------------------------------------------
// Account info, history, detail
// ---------------------------------------------------------------------------------------------

async fn account_views(kind: AccountType) {
    let account = funded(kind);
    let key = account.keys.account_xpub(kind, 0);
    let url = account.server.url();
    let regtest = Some(Network::Regtest);
    let mut text = String::new();

    for gap in [None, Some(3)] {
        let info = get_account_info(&key, &url, regtest, gap, Some(kind))
            .await
            .unwrap();
        text.push_str(&format!("account info, gap {gap:?}\n{info:#?}\n\n"));
    }

    let history = get_transaction_history(&key, &url, regtest, Some(kind))
        .await
        .unwrap();
    text.push_str(&format!("history\n{history:#?}\n\n"));

    for name in ["a", "b", "d", "e", "f", "sent", "to_self"] {
        let txid = account.txids[name].to_string();
        let detail = get_transaction_detail(&key, &url, &txid, regtest, Some(kind))
            .await
            .unwrap();
        text.push_str(&format!("detail of {name}\n{detail:#?}\n\n"));
    }

    // The parent of a payment is fetched by the sync and is not the account's.
    let parent = account.server.foreign_coin(1).txid.to_string();
    let missing = get_transaction_detail(&key, &url, &parent, regtest, Some(kind)).await;
    text.push_str(&format!(
        "detail of a transaction of somebody else\n{missing:?}\n"
    ));

    check(&format!("account_{}", kind_name(kind)), &text);
}

#[tokio::test]
async fn account_views_legacy() {
    account_views(AccountType::Legacy).await;
}

#[tokio::test]
async fn account_views_wrapped_segwit() {
    account_views(AccountType::WrappedSegwit).await;
}

#[tokio::test]
async fn account_views_native_segwit() {
    account_views(AccountType::NativeSegwit).await;
}

#[tokio::test]
async fn account_views_taproot() {
    account_views(AccountType::Taproot).await;
}

// ---------------------------------------------------------------------------------------------
// Compose
// ---------------------------------------------------------------------------------------------

async fn compose_cases(kind: AccountType) {
    let account = funded(kind);
    let keys = &account.keys;
    let p2wpkh = foreign(keys, AccountType::NativeSegwit, 1);
    let p2tr = foreign(keys, AccountType::Taproot, 1);
    let p2pkh = foreign(keys, AccountType::Legacy, 1);
    let p2sh = foreign(keys, AccountType::WrappedSegwit, 1);
    let largest = Some(CoinSelection::LargestFirst);
    let oldest = Some(CoinSelection::OldestFirst);
    let mut text = String::new();

    let mut case = |name: &str, results: Vec<ComposeResult>, signable: bool| {
        text.push_str(&format!(
            "{name}\n{}\n",
            describe_compose(keys, &results, signable)
        ));
    };

    case(
        "largest first, 120,000 at three rates: a change address per rate",
        compose(
            account.wallet(true),
            vec![pay(&p2wpkh, 120_000)],
            &[1.0, 2.5, 10.0],
            largest.clone(),
        )
        .await,
        true,
    );
    case(
        "oldest first, 110,000",
        compose(
            account.wallet(true),
            vec![pay(&p2wpkh, 110_000)],
            &[3.0],
            oldest,
        )
        .await,
        true,
    );
    case(
        "send max: every coin but the coinbase 99 blocks under the tip",
        compose(
            account.wallet(true),
            vec![send_max(&p2tr)],
            &[1.0, 5.0],
            None,
        )
        .await,
        true,
    );
    case(
        "send max beside a payment",
        compose(
            account.wallet(true),
            vec![pay(&p2pkh, 20_000), send_max(&p2tr)],
            &[2.0],
            None,
        )
        .await,
        true,
    );
    case(
        "OP_RETURN beside a payment",
        compose(
            account.wallet(true),
            vec![
                ComposeOutput::OpReturn {
                    data_hex: "6269746b6974".to_string(),
                },
                pay(&p2pkh, 30_000),
            ],
            &[2.0],
            largest.clone(),
        )
        .await,
        true,
    );
    case(
        "without a fingerprint",
        compose(
            account.wallet(false),
            vec![pay(&p2wpkh, 50_000)],
            &[2.0],
            largest.clone(),
        )
        .await,
        false,
    );
    case(
        "more than the account holds, branch and bound",
        compose(
            account.wallet(true),
            vec![pay(&p2wpkh, 1_000_000_000)],
            &[2.0],
            None,
        )
        .await,
        true,
    );
    case(
        "more than the account holds, largest first",
        compose(
            account.wallet(true),
            vec![pay(&p2wpkh, 1_000_000_000)],
            &[2.0],
            largest.clone(),
        )
        .await,
        true,
    );
    case(
        "a payment under the dust limit",
        compose(account.wallet(true), vec![pay(&p2wpkh, 100)], &[2.0], None).await,
        true,
    );
    case(
        "rates that are no whole numbers",
        compose(
            account.wallet(true),
            vec![pay(&p2sh, 70_000)],
            &[1.337, 0.5, 123.456],
            largest.clone(),
        )
        .await,
        true,
    );
    case(
        "a payment to an address of the account",
        compose(
            account.wallet(true),
            vec![pay(&account.ext(9), 50_000)],
            &[2.0],
            largest.clone(),
        )
        .await,
        true,
    );
    case(
        "what is left is under the dust limit and goes to the fee",
        compose(
            account.wallet(true),
            vec![pay(&p2wpkh, 99_700)],
            &[1.0],
            largest.clone(),
        )
        .await,
        true,
    );
    case(
        "a rate the coins cannot pay, then one they can: the failed build took a change address",
        compose(
            account.wallet(true),
            vec![pay(&p2wpkh, 120_000)],
            &[3000.0, 1.0],
            largest.clone(),
        )
        .await,
        true,
    );
    case(
        "a rate that is no number, and none at all",
        [
            compose(
                account.wallet(true),
                vec![pay(&p2wpkh, 50_000)],
                &[f32::NAN, 1.0],
                largest.clone(),
            )
            .await,
            compose(
                account.wallet(true),
                vec![pay(&p2wpkh, 50_000)],
                &[],
                largest,
            )
            .await,
        ]
        .concat(),
        true,
    );

    check(&format!("compose_{}", kind_name(kind)), &text);
}

#[tokio::test]
async fn compose_cases_legacy() {
    compose_cases(AccountType::Legacy).await;
}

#[tokio::test]
async fn compose_cases_wrapped_segwit() {
    compose_cases(AccountType::WrappedSegwit).await;
}

#[tokio::test]
async fn compose_cases_native_segwit() {
    compose_cases(AccountType::NativeSegwit).await;
}

#[tokio::test]
async fn compose_cases_taproot() {
    compose_cases(AccountType::Taproot).await;
}

/// An account whose only history is one payment per entry of `coins`, at external 0, 1, ...
fn account_with_coins(kind: AccountType, coins: &[u64]) -> Funded {
    let account = Funded {
        server: FakeElectrum::start(300),
        keys: Keys::new(),
        kind,
        txids: BTreeMap::new(),
    };
    for (index, sats) in coins.iter().enumerate() {
        let tx = account
            .server
            .payment(&[(account.ext(index as u32), *sats)]);
        account.server.confirm_at(100 + index, &tx);
    }
    account
}

/// The default selection, branch and bound, where it draws nothing at random.
async fn branch_and_bound_cases(kind: AccountType) {
    let keys = Keys::new();
    let to = foreign(&keys, AccountType::NativeSegwit, 2);
    let mut text = String::new();

    let one = account_with_coins(kind, &[100_000]);
    for (name, sats, rate) in [
        ("one coin, change", 50_000, 2.0),
        ("one coin, the rest is under the dust limit", 99_700, 1.0),
    ] {
        let results = compose(one.wallet(true), vec![pay(&to, sats)], &[rate], None).await;
        text.push_str(&format!(
            "{name}\n{}\n",
            describe_compose(&keys, &results, true)
        ));
    }
    let small = account_with_coins(kind, &[400]);
    let results = compose(small.wallet(true), vec![send_max(&to)], &[5.0], None).await;
    text.push_str(&format!(
        "send max of a coin that cannot pay its fee\n{}\n",
        describe_compose(&keys, &results, true)
    ));

    // Three coins. Find the lowest amount, in steps of 20, that the coins of 40,000 and 35,000
    // pay with nothing worth a change output left: an exact match, which no draw decides.
    let three = account_with_coins(kind, &[70_000, 40_000, 35_000]);
    let exact = |results: &[ComposeResult]| match &results[0] {
        ComposeResult::Success { psbt, .. } => {
            let psbt = decode_psbt(psbt);
            let coins: BTreeSet<u64> = psbt_prevouts(&psbt)
                .iter()
                .map(|o| o.value.to_sat())
                .collect();
            psbt.unsigned_tx.output.len() == 1 && coins == BTreeSet::from([40_000, 35_000])
        }
        ComposeResult::Error { .. } => false,
    };
    let mut found = None;
    'amounts: for sats in (73_000..75_000).step_by(20) {
        // A draw gives these two coins one time in three; ten times in a row is no draw.
        for _ in 0..10 {
            let results = compose(three.wallet(true), vec![pay(&to, sats)], &[5.0], None).await;
            if !exact(&results) {
                continue 'amounts;
            }
        }
        found = Some(sats);
        break;
    }
    let sats = found.expect("no amount is matched exactly");
    let results = compose(three.wallet(true), vec![pay(&to, sats)], &[5.0], None).await;
    text.push_str(&format!(
        "three coins, {sats} is the lowest amount two of them match exactly\n{}\n",
        describe_compose(&keys, &results, true)
    ));

    // Where nothing matches, a draw picks. Every outcome it can give, each compared in full.
    let mut outcomes = BTreeSet::new();
    for _ in 0..80 {
        let results = compose(three.wallet(true), vec![pay(&to, 60_000)], &[2.0], None).await;
        outcomes.insert(describe_compose(&keys, &results, true));
    }
    text.push_str(&format!(
        "three coins, 60,000: the {} outcomes of the draw\n",
        outcomes.len()
    ));
    for outcome in outcomes {
        text.push_str(&format!("{outcome}\n"));
    }

    check(&format!("branch_and_bound_{}", kind_name(kind)), &text);
}

#[tokio::test]
async fn branch_and_bound_cases_legacy() {
    branch_and_bound_cases(AccountType::Legacy).await;
}

#[tokio::test]
async fn branch_and_bound_cases_wrapped_segwit() {
    branch_and_bound_cases(AccountType::WrappedSegwit).await;
}

#[tokio::test]
async fn branch_and_bound_cases_native_segwit() {
    branch_and_bound_cases(AccountType::NativeSegwit).await;
}

#[tokio::test]
async fn branch_and_bound_cases_taproot() {
    branch_and_bound_cases(AccountType::Taproot).await;
}

// ---------------------------------------------------------------------------------------------
// The cached wallet behind compose
// ---------------------------------------------------------------------------------------------

fn spent_by(result: &ComposeResult) -> u64 {
    match result {
        ComposeResult::Success { psbt, .. } => psbt_prevouts(&decode_psbt(psbt))
            .iter()
            .map(|o| o.value.to_sat())
            .sum(),
        ComposeResult::Error { error } => panic!("compose failed: {error}"),
    }
}

/// A transaction the server stops listing is out of the cached wallet at the next compose,
/// whether it was in the mempool or in a block, and what the wallet has is not fetched again.
#[tokio::test]
async fn cached_wallet_follows_the_server() {
    let account = funded(AccountType::NativeSegwit);
    let to = foreign(&account.keys, AccountType::NativeSegwit, 3);
    let everything = || compose(account.wallet(true), vec![send_max(&to)], &[1.0], None);

    assert_eq!(spent_by(&everything().await[0]), 319_000);
    let fetched = account.server.count("blockchain.transaction.get");
    assert!(fetched > 0);

    assert_eq!(spent_by(&everything().await[0]), 319_000);
    assert_eq!(
        account.server.count("blockchain.transaction.get"),
        fetched,
        "a second compose fetched a transaction again"
    );

    account.server.unlist(&account.txids["d"]);
    assert_eq!(spent_by(&everything().await[0]), 289_000);

    account.server.unlist(&account.txids["a"]);
    assert_eq!(spent_by(&everything().await[0]), 189_000);

    // A new coin is picked up, and the one a new block matured.
    let more = account.server.payment(&[(account.ext(10), 5_000)]);
    account.server.mine(&[more]);
    assert_eq!(spent_by(&everything().await[0]), 189_000 + 5_000 + 50_000);
    assert_eq!(
        account.server.count("blockchain.transaction.get"),
        fetched + 2,
        "only the new transaction and its parent are fetched"
    );
}

/// A replacement that reaches the server during a scan can be listed next to what it replaced.
/// The account has one of them: the one with the higher fee, or the one in a block.
#[tokio::test]
async fn one_of_two_conflicting_transactions_counts() {
    // Txids decide nothing: several amounts give both orders.
    for extra in 0..6 {
        let account = account_with_coins(AccountType::NativeSegwit, &[100_000]);
        let server = &account.server;
        let key = account.keys.account_xpub(AccountType::NativeSegwit, 0);
        let to = foreign(&account.keys, AccountType::NativeSegwit, 3);
        let regtest = Some(Network::Regtest);
        let listed = || async {
            let url = server.url();
            let history =
                get_transaction_history(&key, &url, regtest, Some(AccountType::NativeSegwit))
                    .await
                    .unwrap();
            let mut txids: Vec<String> = history
                .transactions
                .iter()
                .map(|tx| tx.txid.clone())
                .collect();
            txids.sort();
            txids
        };
        let all_of = || async {
            let everything = compose(account.wallet(true), vec![send_max(&to)], &[1.0], None).await;
            spent_by(&everything[0])
        };
        let before = listed().await;
        assert_eq!(before.len(), 1);
        let coin = OutPoint::new(before[0].parse().unwrap(), 0);
        let with = |more: &[Txid]| {
            let mut txids = before.clone();
            txids.extend(more.iter().map(|txid| txid.to_string()));
            txids.sort();
            txids
        };
        let paying = |change: u32, fee: u64| {
            let rest = 70_000 - extra - fee;
            FakeElectrum::tx(
                &[coin],
                &[(to.clone(), 30_000 + extra), (account.int(change), rest)],
            )
        };

        let first = server.to_mempool(&paying(0, 1_000));
        assert_eq!(all_of().await, 69_000 - extra);
        // The change of the first one is spent, with a fee above the replacement's.
        let child = server.to_mempool(&FakeElectrum::tx(
            &[OutPoint::new(first, 1)],
            &[(account.int(2), 60_000)],
        ));
        assert_eq!(listed().await, with(&[first, child]));
        assert_eq!(all_of().await, 60_000);

        let second = server.to_mempool(&paying(1, 2_000));
        assert_eq!(listed().await, with(&[second]));
        assert_eq!(all_of().await, 68_000 - extra);

        // The first one is in a block after all, and its child counts again.
        server.unlist(&first);
        server.mine(&[paying(0, 1_000)]);
        assert_eq!(listed().await, with(&[first, child]));
        assert_eq!(all_of().await, 60_000);
    }
}

// ---------------------------------------------------------------------------------------------
// Sweep
// ---------------------------------------------------------------------------------------------

/// A transaction as text. The witness of an input that spends a taproot coin is a fresh
/// Schnorr signature on 0.30, so only its shape is written; `verify_transaction` checks it.
fn describe_transaction(tx: &Transaction, prevouts: &[TxOut]) -> String {
    let mut text = format!(
        "  txid {} version {} locktime {}\n",
        tx.compute_txid(),
        tx.version.0,
        tx.lock_time.to_consensus_u32()
    );
    for (txin, prevout) in tx.input.iter().zip(prevouts) {
        let witness = if prevout.script_pubkey.is_p2tr() {
            let sizes: Vec<usize> = txin.witness.iter().map(|item| item.len()).collect();
            format!("taproot signature, item sizes {sizes:?}")
        } else {
            let items: Vec<String> = txin.witness.iter().map(hex::encode).collect();
            format!("{items:?}")
        };
        text.push_str(&format!(
            "  input {} sequence {:#x} spends {} {}\n    script_sig {}\n    witness {}\n",
            txin.previous_output,
            txin.sequence.0,
            prevout.value.to_sat(),
            prevout.script_pubkey.to_hex_string(),
            txin.script_sig.to_hex_string(),
            witness,
        ));
    }
    for txout in &tx.output {
        text.push_str(&format!(
            "  output {} {}\n",
            txout.value.to_sat(),
            txout.script_pubkey.to_hex_string()
        ));
    }
    text
}

/// Coins of the three address types a sweep looks at:
///
/// - legacy: external 0, external 25 (behind a gap over the stop gap), internal 99 (the last
///   script of the first hundred, which makes the scan go on to 200), external 130 (found only
///   because of that), external 250 (out of reach);
/// - nested SegWit: internal 3, in the mempool;
/// - taproot: external 1, and external 2 which was spent again.
fn sweepable() -> (FakeElectrum, Keys) {
    let server = FakeElectrum::start(300);
    let keys = Keys::new();
    let legacy = |chain, index| keys.script(AccountType::Legacy, 0, chain, index);
    let coins = [
        (101, legacy(0, 0), 10_000),
        (102, legacy(0, 25), 20_000),
        (103, legacy(1, 99), 30_000),
        (104, legacy(0, 130), 40_000),
        (105, legacy(0, 250), 50_000),
        (106, keys.script(AccountType::Taproot, 0, 0, 1), 12_000),
    ];
    for (height, script, sats) in coins {
        server.confirm_at(height, &server.payment(&[(script, sats)]));
    }
    server
        .to_mempool(&server.payment(&[(keys.script(AccountType::WrappedSegwit, 0, 1, 3), 15_000)]));
    let spent = server.confirm_at(
        107,
        &server.payment(&[(keys.script(AccountType::Taproot, 0, 0, 2), 9_000)]),
    );
    let away = foreign(&keys, AccountType::NativeSegwit, 4);
    server.confirm_at(
        108,
        &FakeElectrum::tx(&[OutPoint::new(spent, 0)], &[(away, 8_500)]),
    );
    (server, keys)
}

#[tokio::test]
async fn sweep_finds_prepares_and_broadcasts() {
    let (server, keys) = sweepable();
    let url = server.url();
    let regtest = bitcoin::Network::Regtest;
    let to = address_of(&foreign(&keys, AccountType::NativeSegwit, 5));
    let mut text = String::new();

    let balances = BitcoinAddressValidator::check_sweepable_balances(MNEMONIC, regtest, None, &url)
        .await
        .unwrap();
    text.push_str(&format!("balances\n{balances:#?}\n\n"));

    let mut psbts = Vec::new();
    for rate in [None, Some(3)] {
        let preview = BitcoinAddressValidator::prepare_sweep_transaction(
            MNEMONIC, regtest, None, &url, &to, rate,
        )
        .await
        .unwrap();
        let psbt = decode_psbt(&preview.psbt);
        text.push_str(&format!(
            "prepared at {rate:?}\n  total_amount {} estimated_fee {} estimated_vsize {} utxos_count {} amount_after_fees {} destination {}\n",
            preview.total_amount,
            preview.estimated_fee,
            preview.estimated_vsize,
            preview.utxos_count,
            preview.amount_after_fees,
            preview.destination_address,
        ));
        // The sweep's inputs keep the order the wallet lists its coins in.
        let order: Vec<String> = psbt
            .unsigned_tx
            .input
            .iter()
            .map(|txin| txin.previous_output.to_string())
            .collect();
        text.push_str(&format!(
            "  input order {order:#?}\n{}\n",
            describe_psbt(&psbt)
        ));
        psbts.push(preview.psbt);
    }

    let result = BitcoinAddressValidator::broadcast_sweep_transaction(
        &psbts[1], MNEMONIC, regtest, None, &url,
    )
    .await
    .unwrap();
    let sent = server.broadcasts();
    assert_eq!(sent.len(), 1);
    let prevouts = psbt_prevouts(&decode_psbt(&psbts[1]));
    verify_transaction(&sent[0], &prevouts);
    assert_eq!(result.txid, sent[0].compute_txid().to_string());
    text.push_str(&format!(
        "broadcast\n{result:#?}\n{}",
        describe_transaction(&sent[0], &prevouts)
    ));

    // The sweep is in the mempool now and nothing is left.
    let after = BitcoinAddressValidator::check_sweepable_balances(MNEMONIC, regtest, None, &url)
        .await
        .unwrap();
    assert_eq!(after.total_utxos_count, 0);
    let nothing = BitcoinAddressValidator::prepare_sweep_transaction(
        MNEMONIC, regtest, None, &url, &to, None,
    )
    .await;
    assert!(
        matches!(nothing, Err(SweepError::NoUtxosFound)),
        "{nothing:?}"
    );

    check("sweep", &text);
}

/// The passphrase leads to other keys, and a refused broadcast is an error that keeps the
/// server's words.
#[tokio::test]
async fn sweep_with_a_passphrase_and_a_refusal() {
    let (server, keys) = sweepable();
    let url = server.url();
    let regtest = bitcoin::Network::Regtest;
    let to = address_of(&foreign(&keys, AccountType::NativeSegwit, 5));

    let other =
        BitcoinAddressValidator::check_sweepable_balances(MNEMONIC, regtest, Some("x"), &url)
            .await
            .unwrap();
    assert_eq!(other.total_utxos_count, 0);

    let preview = BitcoinAddressValidator::prepare_sweep_transaction(
        MNEMONIC,
        regtest,
        None,
        &url,
        &to,
        Some(2),
    )
    .await
    .unwrap();
    server.refuse_broadcasts("min relay fee not met");
    let refused = BitcoinAddressValidator::broadcast_sweep_transaction(
        &preview.psbt,
        MNEMONIC,
        regtest,
        None,
        &url,
    )
    .await;
    let Err(SweepError::SweepFailed(message)) = refused else {
        panic!("{refused:?}");
    };
    assert!(message.starts_with("Broadcast failed: "), "{message}");
    assert!(message.contains("min relay fee not met"), "{message}");
    assert!(server.broadcasts().is_empty());
}

// ---------------------------------------------------------------------------------------------
// Legacy React Native recovery
// ---------------------------------------------------------------------------------------------

/// The legacy app paid channel closes to P2WPKH scripts of keys from the purposes 44 and 49.
fn legacy_rn_script(keys: &Keys, path: &str) -> ScriptBuf {
    keys.script_of(AccountType::NativeSegwit, keys.key(path))
}

#[tokio::test]
async fn legacy_recovery_scans_and_sweeps() {
    let keys = Keys::new();
    let regtest = bitcoin::Network::Regtest;
    let to = address_of(&foreign(&keys, AccountType::Taproot, 6));
    let mut text = String::new();

    // One coin per server: with one input the transaction is the same on every run. With two,
    // their order comes out of a hash map.
    for (path, sats, confirmed) in [
        ("m/44'/1'/0'/0/2", 11_000, true),
        ("m/49'/1'/0'/1/7", 13_000, false),
    ] {
        let server = FakeElectrum::start(300);
        let coin = server.payment(&[(legacy_rn_script(&keys, path), sats)]);
        if confirmed {
            server.confirm_at(101, &coin);
        } else {
            server.to_mempool(&coin);
        }
        // Past the index limit of 60, and a key of another purpose: neither is found.
        server.confirm_at(
            102,
            &server.payment(&[(legacy_rn_script(&keys, "m/44'/1'/0'/0/70"), 17_000)]),
        );
        server.confirm_at(
            103,
            &server.payment(&[(legacy_rn_script(&keys, "m/84'/1'/0'/0/0"), 19_000)]),
        );
        let url = server.url();

        let found = BitcoinAddressValidator::scan_legacy_rn_native_segwit_recovery_funds(
            MNEMONIC, regtest, &url, 60, None,
        )
        .await
        .unwrap();
        text.push_str(&format!("{path}\nscan\n{found:#?}\n"));

        for rate in [None, Some(4), Some(0)] {
            let preview = BitcoinAddressValidator::prepare_legacy_rn_native_segwit_recovery_sweep(
                MNEMONIC, regtest, &url, &to, rate, 60, None,
            )
            .await
            .unwrap();
            let tx: Transaction =
                bitcoin::consensus::deserialize(&hex::decode(&preview.tx_hex).unwrap()).unwrap();
            verify_transaction(&tx, &[coin.output[0].clone()]);
            text.push_str(&format!("sweep at {rate:?}\n{preview:#?}\n"));
        }

        let too_small = BitcoinAddressValidator::prepare_legacy_rn_native_segwit_recovery_sweep(
            MNEMONIC,
            regtest,
            &url,
            &to,
            Some(1_000),
            60,
            None,
        )
        .await;
        text.push_str(&format!(
            "sweep at a rate the coin cannot pay\n{too_small:?}\n\n"
        ));

        let none = BitcoinAddressValidator::prepare_legacy_rn_native_segwit_recovery_sweep(
            MNEMONIC,
            regtest,
            &url,
            &to,
            None,
            60,
            Some("x"),
        )
        .await;
        assert!(matches!(none, Err(SweepError::NoUtxosFound)), "{none:?}");
    }

    check("legacy_recovery", &text);
}

/// Coins of both purposes in one sweep. A signature is 70 or 71 bytes depending on the order
/// of the inputs, so the amounts are checked against the transaction itself.
#[tokio::test]
async fn legacy_recovery_sweeps_coins_of_both_purposes() {
    let server = FakeElectrum::start(300);
    let keys = Keys::new();
    let coins = [
        server.payment(&[(legacy_rn_script(&keys, "m/44'/1'/0'/0/2"), 11_000)]),
        server.payment(&[(legacy_rn_script(&keys, "m/49'/1'/0'/1/7"), 13_000)]),
        server.payment(&[(legacy_rn_script(&keys, "m/49'/1'/0'/0/59"), 9_000)]),
    ];
    server.confirm_at(101, &coins[0]);
    server.to_mempool(&coins[1]);
    server.confirm_at(102, &coins[2]);
    let url = server.url();
    let regtest = bitcoin::Network::Regtest;
    let to = foreign(&keys, AccountType::Taproot, 6);

    let found = BitcoinAddressValidator::scan_legacy_rn_native_segwit_recovery_funds(
        MNEMONIC, regtest, &url, 60, None,
    )
    .await
    .unwrap();
    assert_eq!((found.total_amount, found.outputs_count), (33_000, 3));

    let preview = BitcoinAddressValidator::prepare_legacy_rn_native_segwit_recovery_sweep(
        MNEMONIC,
        regtest,
        &url,
        &address_of(&to),
        Some(5),
        60,
        None,
    )
    .await
    .unwrap();
    let tx: Transaction =
        bitcoin::consensus::deserialize(&hex::decode(&preview.tx_hex).unwrap()).unwrap();
    let prevouts: Vec<TxOut> = tx
        .input
        .iter()
        .map(|input| {
            let coin = coins
                .iter()
                .find(|coin| coin.compute_txid() == input.previous_output.txid)
                .expect("the sweep spends a coin of the test");
            coin.output[input.previous_output.vout as usize].clone()
        })
        .collect();
    verify_transaction(&tx, &prevouts);
    assert_eq!(tx.input.len(), 3);
    assert!(tx.input.iter().all(|input| input.sequence.0 == 0xffff_ffff));
    assert_eq!((tx.version.0, tx.lock_time.to_consensus_u32()), (2, 0));
    assert_eq!(tx.output.len(), 1);
    assert_eq!(tx.output[0].script_pubkey, to);
    assert_eq!(preview.txid, tx.compute_txid().to_string());
    assert_eq!(preview.total_amount, 33_000);
    assert_eq!(preview.outputs_count, 3);
    assert_eq!(preview.estimated_fee, preview.estimated_vsize * 5);
    assert_eq!(preview.amount_after_fees, 33_000 - preview.estimated_fee);
    assert_eq!(tx.output[0].value.to_sat(), preview.amount_after_fees);
    // The size is that of a signed probe, whose signatures may be a byte off the final ones.
    assert!(preview.estimated_vsize.abs_diff(tx.vsize() as u64) <= 1);
}

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

fn refused_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("tcp://{}", listener.local_addr().unwrap())
}

/// The error a call returns when the server fails, with the text this module puts in front.
/// What the Electrum library adds after it is not part of the fixture.
#[tokio::test]
async fn errors_keep_their_case_and_their_words() {
    let account = funded(AccountType::NativeSegwit);
    let key = account.keys.account_xpub(AccountType::NativeSegwit, 0);
    let regtest = Some(Network::Regtest);
    let to = foreign(&account.keys, AccountType::NativeSegwit, 7);
    let net = bitcoin::Network::Regtest;
    let mut seen = Vec::<String>::new();
    let mut text = String::new();
    let mut note = |name: &str, error: String, keep: usize| {
        seen.push(error.clone());
        let kept: String = error.chars().take(keep).collect();
        text.push_str(&format!("{name}\n  {kept}\n"));
    };

    // No server.
    let down = refused_url();
    let e = get_account_info(&key, &down, regtest, None, None)
        .await
        .unwrap_err();
    assert!(matches!(e, AccountInfoError::ElectrumError { .. }), "{e:?}");
    note("account info, no server", e.to_string(), 60);
    let e = get_transaction_history(&key, &down, regtest, None)
        .await
        .unwrap_err();
    assert!(matches!(e, AccountInfoError::ElectrumError { .. }), "{e:?}");
    note("history, no server", e.to_string(), 60);
    let mut wallet = account.wallet(true);
    wallet.electrum_url = down.clone();
    let results = compose(wallet, vec![pay(&to, 1_000)], &[1.0, 2.0], None).await;
    assert_eq!(results.len(), 2);
    for result in results {
        let ComposeResult::Error { error } = result else {
            panic!("composed without a server");
        };
        note("compose, no server", error, 60);
    }
    let e = BitcoinAddressValidator::check_sweepable_balances(MNEMONIC, net, None, &down)
        .await
        .unwrap_err();
    assert!(matches!(e, SweepError::SweepFailed(_)), "{e:?}");
    note("sweep check, no server", e.to_string(), 58);
    let e = BitcoinAddressValidator::scan_legacy_rn_native_segwit_recovery_funds(
        MNEMONIC, net, &down, 5, None,
    )
    .await
    .unwrap_err();
    note("recovery scan, no server", e.to_string(), 58);

    // A server that answers the history of a script with an error.
    let url = account.server.url();
    account
        .server
        .fail(Some("blockchain.scripthash.get_history"));
    let e = get_account_info(&key, &url, regtest, None, None)
        .await
        .unwrap_err();
    assert!(matches!(e, AccountInfoError::SyncError { .. }), "{e:?}");
    note("account info, failing history", e.to_string(), 1_000);
    let e = get_transaction_detail(&key, &url, &account.txids["a"].to_string(), regtest, None)
        .await
        .unwrap_err();
    assert!(matches!(e, AccountInfoError::SyncError { .. }), "{e:?}");
    note("detail, failing history", e.to_string(), 1_000);
    let results = compose(account.wallet(true), vec![pay(&to, 1_000)], &[1.0], None).await;
    let ComposeResult::Error { error } = &results[0] else {
        panic!("composed without a history");
    };
    note("compose, failing history", error.clone(), 1_000);
    let e = BitcoinAddressValidator::check_sweepable_balances(MNEMONIC, net, None, &url)
        .await
        .unwrap_err();
    note("sweep check, failing history", e.to_string(), 1_000);
    let e = BitcoinAddressValidator::prepare_sweep_transaction(
        MNEMONIC,
        net,
        None,
        &url,
        &address_of(&to),
        None,
    )
    .await
    .unwrap_err();
    note("sweep prepare, failing history", e.to_string(), 1_000);
    let listener = Arc::new(Events::default());
    let e = start_watcher(
        watcher_params("failing-history", &account, None),
        listener.clone(),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, AccountInfoError::SyncError { .. }), "{e:?}");
    note("watcher, failing history", e.to_string(), 1_000);
    account.server.fail(None);

    // The recovery scan asks for unspent coins.
    account
        .server
        .fail(Some("blockchain.scripthash.listunspent"));
    let e = BitcoinAddressValidator::scan_legacy_rn_native_segwit_recovery_funds(
        MNEMONIC, net, &url, 5, None,
    )
    .await
    .unwrap_err();
    note("recovery scan, failing unspent", e.to_string(), 1_000);
    account.server.fail(None);

    // Input the calls refuse before any request.
    let e = BitcoinAddressValidator::prepare_sweep_transaction(
        MNEMONIC,
        net,
        None,
        &url,
        "not an address",
        None,
    )
    .await
    .unwrap_err();
    note("sweep prepare, no address", e.to_string(), 52);
    let mainnet = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
    let e = BitcoinAddressValidator::prepare_sweep_transaction(
        MNEMONIC, net, None, &url, mainnet, None,
    )
    .await
    .unwrap_err();
    note(
        "sweep prepare, address of another network",
        e.to_string(),
        62,
    );
    let e = BitcoinAddressValidator::check_sweepable_balances("legal winner", net, None, &url)
        .await
        .unwrap_err();
    assert!(matches!(e, SweepError::InvalidMnemonic), "{e:?}");
    let e = BitcoinAddressValidator::broadcast_sweep_transaction("AAAA", MNEMONIC, net, None, &url)
        .await
        .unwrap_err();
    note("sweep broadcast, no PSBT", e.to_string(), 52);
    let results = compose(
        account.wallet(true),
        vec![ComposeOutput::Payment {
            address: mainnet.to_string(),
            amount_sats: 1_000,
        }],
        &[1.0],
        None,
    )
    .await;
    let ComposeResult::Error { error } = &results[0] else {
        panic!("composed to another network");
    };
    note("compose, address of another network", error.clone(), 39);

    // Nothing a call returns names the seed or a private key.
    for error in &seen {
        for secret in ["sausage", "winner", "yellow", "prv"] {
            assert!(!error.contains(secret), "{error}");
        }
    }
    check("errors", &text);
}

// ---------------------------------------------------------------------------------------------
// Watcher
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Events {
    seen: Mutex<Vec<WatcherEvent>>,
}

impl EventListener for Events {
    fn on_event(&self, _watcher_id: String, event: WatcherEvent) {
        self.seen.lock().unwrap().push(event);
    }
}

impl Events {
    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// Waits for an event from position `from` on that `wanted` accepts, and returns it with
    /// the position after it.
    fn wait(
        &self,
        from: usize,
        what: &str,
        wanted: impl Fn(&WatcherEvent) -> bool,
    ) -> (WatcherEvent, usize) {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            {
                let seen = self.seen.lock().unwrap();
                if let Some(at) = seen.iter().skip(from).position(&wanted) {
                    return (seen[from + at].clone(), from + at + 1);
                }
                if Instant::now() > deadline {
                    panic!(
                        "no event with {what}; seen: {:#?}",
                        &seen[from.min(seen.len())..]
                    );
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Waits for a list of `transactions` transactions of which `confirmed` are confirmed.
    fn wait_for_list(&self, from: usize, transactions: usize, confirmed: usize) -> (String, usize) {
        let (event, next) = self.wait(
            from,
            &format!("{transactions} transactions, {confirmed} confirmed"),
            |event| match event {
                WatcherEvent::TransactionsChanged { activities, .. } => {
                    activities.len() == transactions
                        && activities.iter().filter(|a| is_confirmed(a)).count() == confirmed
                }
                _ => false,
            },
        );
        (describe_event(&event), next)
    }
}

fn is_confirmed(activity: &Activity) -> bool {
    matches!(activity, Activity::Onchain(onchain) if onchain.confirmed)
}

/// An event as text. A transaction in the mempool carries the time of the event, which is
/// written as 0 here.
fn describe_event(event: &WatcherEvent) -> String {
    let mut event = event.clone();
    if let WatcherEvent::TransactionsChanged { activities, .. } = &mut event {
        for activity in activities {
            if let Activity::Onchain(onchain) = activity {
                if !onchain.confirmed {
                    onchain.timestamp = 0;
                }
            }
        }
    }
    format!("{event:#?}")
}

fn watcher_params(id: &str, account: &Funded, gap: Option<u32>) -> WatcherParams {
    WatcherParams {
        watcher_id: id.to_string(),
        wallet_id: "wallet".to_string(),
        extended_key: account.keys.account_xpub(account.kind, 0),
        electrum_url: account.server.url(),
        network: Some(Network::Regtest),
        account_type: Some(account.kind),
        gap_limit: gap,
    }
}

#[tokio::test]
async fn watcher_reports_what_the_server_lists() {
    let account = account_with_coins(AccountType::NativeSegwit, &[50_000]);
    let server = &account.server;
    let events = Arc::new(Events::default());
    let id = "characterisation";
    start_watcher(watcher_params(id, &account, Some(3)), events.clone())
        .await
        .unwrap();
    let mut text = String::new();

    let (state, at) = events.wait_for_list(0, 1, 1);
    text.push_str(&format!("after the start\n{state}\n\n"));
    assert_eq!(at, 1, "the first event is the list");

    // External 1 is one of the scripts watched from the start.
    let second = server.to_mempool(&server.payment(&[(account.ext(1), 7_000)]));
    let (state, at) = events.wait_for_list(at, 2, 1);
    text.push_str(&format!("a payment in the mempool\n{state}\n\n"));

    let second_tx = server.transaction(&second).unwrap();
    server.mine(&[second_tx]);
    let (state, at) = events.wait_for_list(at, 2, 2);
    text.push_str(&format!("the payment in a block\n{state}\n\n"));

    // External 4 came into the watched range when external 1 was used. No block follows, so
    // only its own notification can report it.
    let far = server.to_mempool(&server.payment(&[(account.ext(4), 9_000)]));
    let (state, at) = events.wait_for_list(at, 3, 2);
    text.push_str(&format!(
        "a payment to an address watched since the last one\n{state}\n\n"
    ));

    server.unlist(&far);
    let (state, at) = events.wait_for_list(at, 2, 2);
    text.push_str(&format!(
        "the server no longer lists that payment\n{state}\n\n"
    ));

    // Change is watched too, and does not move the receive address.
    let spend = FakeElectrum::tx(
        &[OutPoint::new(second, 0)],
        &[
            (foreign(&account.keys, AccountType::NativeSegwit, 8), 2_000),
            (account.int(0), 4_500),
        ],
    );
    server.to_mempool(&spend);
    let (state, at) = events.wait_for_list(at, 3, 2);
    text.push_str(&format!("a payment out with change\n{state}\n\n"));

    server.set_offline(true);
    let (lost, at) = events.wait(at, "a lost connection", |e| {
        matches!(e, WatcherEvent::Disconnected { .. })
    });
    let WatcherEvent::Disconnected { message } = lost else {
        unreachable!()
    };
    assert!(message.starts_with("Connection lost: "), "{message}");
    // What happens while the watcher is away is reported when it is back.
    server.mine(&[spend]);
    server.set_offline(false);
    let (_, at) = events.wait(at, "a new connection", |e| {
        matches!(e, WatcherEvent::Reconnected)
    });
    let (state, at) = events.wait_for_list(at, 3, 3);
    text.push_str(&format!("after a lost connection and a block\n{state}\n\n"));

    stop_watcher(id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while server.count("blockchain.scripthash.unsubscribe") == 0 {
        assert!(
            Instant::now() < deadline,
            "the stopped watcher never unsubscribed"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let seen = events.count();
    assert!(seen >= at);
    server.to_mempool(&server.payment(&[(account.ext(2), 3_000)]));
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(events.count(), seen, "a stopped watcher sent an event");

    // The id is free again.
    start_watcher(watcher_params(id, &account, Some(3)), events.clone())
        .await
        .unwrap();
    stop_watcher(id).unwrap();

    check("watcher", &text);
}
