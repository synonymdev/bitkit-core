use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use super::*;

const SEED: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
const OTHER_SEED: &str =
    "legal winner thank year wave sausage worth useful legal winner thank yellow";
const PAYEE: &str = "bcrt1qdp8zwu9xk08p3dvkz4qyavmfaadkr4lnvwfah2";
const DELIVERED: u64 = 50_000;
const TIP: u32 = 1_000;
const TIMEOUT: u32 = TIP + 144;
const NOW_S: u64 = 1_700_000_100;

pub(crate) fn address(byte: u8) -> String {
    let key = bitcoin::secp256k1::SecretKey::from_slice(&[byte; 32]).unwrap();
    let key = bitcoin::CompressedPublicKey(key.public_key(&Secp256k1::new()));
    Address::p2wpkh(&key, Network::Regtest).to_string()
}

fn pay_to() -> PubkySwapPayTo {
    PubkySwapPayTo {
        address: PAYEE.into(),
        amount_sat: DELIVERED,
    }
}

/// The app holds the swap's Dispatch claim.
fn held() -> PubkySwapClaimFacts {
    PubkySwapClaimFacts {
        claim_held: true,
        ..Default::default()
    }
}

fn b64(value: &Value) -> String {
    URL_SAFE_NO_PAD.encode(value.to_string())
}

fn kept(body: &Value) -> Value {
    json!({ "msg": b64(&json!({ "body": body })) })
}

fn invoice(payment_hash: [u8; 32], sat: u64, cltv: u64, currency: Currency) -> String {
    let key = bitcoin::secp256k1::SecretKey::from_slice(&[8; 32]).unwrap();
    lightning_invoice::InvoiceBuilder::new(currency)
        .description("swap".into())
        .payment_hash(bitcoin::hashes::sha256::Hash::from_byte_array(payment_hash))
        .payment_secret(lightning_invoice::PaymentSecret([3; 32]))
        .duration_since_epoch(std::time::Duration::from_secs(NOW_S - 100))
        .amount_milli_satoshis(sat * 1_000)
        .min_final_cltv_expiry_delta(cltv)
        .build_signed(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &key))
        .unwrap()
        .to_string()
}
use lightning_invoice::Currency;

/// One swap as its quote, commit and contract bodies, which a test changes before use.
struct Swap {
    quote: Value,
    commit: Value,
    contract: Value,
    record: Value,
    keys: SwapKeys,
}

impl Swap {
    fn new() -> Self {
        let public = new_keys(SEED, None).unwrap();
        let index = keys::index_from_owner_ref(&public.owner_ref).unwrap();
        let keys = keys::swap_keys(SEED, None, &index).unwrap();
        let provider = bitcoin::secp256k1::SecretKey::from_slice(&[9; 32]).unwrap();
        let provider = PublicKey::new(provider.public_key(&Secp256k1::new()));
        let script = lock_script(&keys.payment_hash, &keys.claim_pubkey, &provider, TIMEOUT);
        let lockup = lockup_sat(&pay_to(), &address(2), 5, Network::Regtest).unwrap();
        let quote_id = uuid::Uuid::new_v4().to_string();
        Self {
            quote: json!({
                "quote_id": quote_id, "dir": "reverse", "from": LIGHTNING,
                "to": "btc-regtest-p2wpkh", "amount_sat": lockup.to_string(),
                "service_fee_sat": "200", "onchain_fee_sat": "300",
                "total_sat": (lockup + 500).to_string(), "fee_rate_sat_vb": 2,
                "htlc_timeout_blocks": 144, "required_confirmations": 2,
                "fund_within_secs": 600, "lock_profiles": ["p2wsh"], "valid_until": NOW_S + 200,
            }),
            commit: json!({
                "quote_id": quote_id, "lock_profile": "p2wsh",
                "payment_hash": public.payment_hash_hex, "owner_ref": public.owner_ref,
                "claim_pubkey": public.claim_pubkey_hex,
            }),
            contract: json!({
                "quote_id": quote_id, "swap_id": uuid::Uuid::new_v4().to_string(),
                "lock_profile": "p2wsh", "onchain_amount_sat": lockup.to_string(),
                "timeout_block_height": TIMEOUT, "provider_pubkey": provider.to_string(),
                "lock": {
                    "address": Address::p2wsh(&script, Network::Regtest).to_string(),
                    "script": script.to_hex_string(),
                },
                "invoice": invoice(keys.payment_hash, lockup + 500, 216, Currency::Regtest),
            }),
            record: json!({
                "observed": {}, "uploaded": false, "future_member": 1,
                "paykit": {
                    "attempt_id": "AAAAAAAAAAAAAAAAAAAAAA",
                    "pay_to": { "address": PAYEE, "amount_sat": DELIVERED.to_string() },
                },
            }),
            keys,
        }
    }

    fn lockup(&self) -> u64 {
        self.quote["amount_sat"].as_str().unwrap().parse().unwrap()
    }

    fn lockup_spk(&self) -> ScriptBuf {
        parse_address(
            self.contract["lock"]["address"].as_str().unwrap(),
            Network::Regtest,
        )
        .unwrap()
        .script_pubkey()
    }

    fn record(&self) -> String {
        let mut record = self.record.clone();
        let message = b64(&json!({ "body": self.quote }));
        record["quote"] = json!(b64(&json!({ "message": message })));
        record["commit"] = kept(&self.commit);
        record["contract"] = kept(&self.contract);
        record.to_string()
    }

    fn check(&self, seed: &str) -> Result<PubkySwapDispatchContract, PubkySwapError> {
        let contract = kept(&self.contract).to_string();
        check_contract_at(&self.record(), &contract, TIP, NOW_S, seed, None)
    }

    fn funding(&self, sat: u64) -> Transaction {
        Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn::default()],
            output: vec![
                TxOut {
                    value: Amount::from_sat(700),
                    script_pubkey: ScriptBuf::new(),
                },
                TxOut {
                    value: Amount::from_sat(sat),
                    script_pubkey: self.lockup_spk(),
                },
            ],
        }
    }
}

fn refused<T: std::fmt::Debug>(result: Result<T, PubkySwapError>, why: &str) {
    match result {
        Err(e) if e.to_string().contains(why) => {}
        other => panic!("expected a refusal naming {why:?}, got {other:?}"),
    }
}

#[test]
fn a_contract_with_the_wallets_own_keys_passes_and_gives_the_records_lockup() {
    let swap = Swap::new();
    let checked = swap.check(SEED).unwrap();
    assert_eq!(checked.debit_sat, swap.lockup() + 500);
    assert_eq!(
        checked.payment_hash_hex,
        hex::encode(swap.keys.payment_hash)
    );
    let lockup: Value = serde_json::from_str(&checked.lockup).unwrap();
    assert_eq!(
        lockup,
        json!({
            "address": swap.contract["lock"]["address"], "lock_profile": "p2wsh",
            "amount_sat": swap.quote["amount_sat"], "timeout_block_height": TIMEOUT,
        })
    );
    refused(swap.check(OTHER_SEED), "not this wallet's");
}

#[test]
fn a_contract_that_differs_from_its_terms_is_refused() {
    let cases: [(&str, Value, &str); 9] = [
        ("quote_id", json!("other"), "not of one swap"),
        ("swap_id", json!("../x"), "not a UUID"),
        ("lock_profile", json!("taproot_boltz"), "P2WSH"),
        ("onchain_amount_sat", json!("1"), "quoted amount"),
        ("timeout_block_height", json!(TIMEOUT + 1), "lock is not"),
        ("timeout_block_height", json!(500_000_000), "block height"),
        ("provider_pubkey", json!("02"), "compressed"),
        (
            "lock",
            json!({ "address": PAYEE, "script": "51" }),
            "lock is not",
        ),
        ("invoice", Value::Null, "no hold invoice"),
    ];
    for (member, value, why) in cases {
        let mut swap = Swap::new();
        swap.contract[member] = value;
        refused(swap.check(SEED), why);
    }
}

#[test]
fn a_timeout_more_than_three_blocks_off_is_refused() {
    let swap = Swap::new();
    let contract = kept(&swap.contract).to_string();
    let at = |tip| check_contract_at(&swap.record(), &contract, tip, NOW_S, SEED, None);
    assert!(at(TIP - 3).is_ok() && at(TIP + 3).is_ok());
    refused(at(TIP - 4), "times out");
    refused(at(TIP + 4), "times out");
}

#[test]
fn a_hold_invoice_that_differs_from_the_quote_is_refused() {
    let base = Swap::new();
    let (hash, total) = (base.keys.payment_hash, base.lockup() + 500);
    let cases = [
        (
            invoice([4; 32], total, 216, Currency::Regtest),
            "payment hash",
        ),
        (invoice(hash, total + 1, 216, Currency::Regtest), "amount"),
        (invoice(hash, total, 217, Currency::Regtest), "too long"),
        (invoice(hash, total, 216, Currency::Bitcoin), "network"),
    ];
    let mut swap = base;
    for (invoice, why) in cases {
        swap.contract["invoice"] = json!(invoice);
        refused(swap.check(SEED), why);
    }
    let swap = Swap::new();
    let contract = kept(&swap.contract).to_string();
    // A total no invoice can ask for matches none, one without an amount included.
    let key = bitcoin::secp256k1::SecretKey::from_slice(&[8; 32]).unwrap();
    let open = lightning_invoice::InvoiceBuilder::new(Currency::Regtest)
        .description("swap".into())
        .payment_hash(bitcoin::hashes::sha256::Hash::from_byte_array(hash))
        .payment_secret(lightning_invoice::PaymentSecret([3; 32]))
        .duration_since_epoch(std::time::Duration::from_secs(NOW_S))
        .min_final_cltv_expiry_delta(216)
        .build_signed(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &key))
        .unwrap()
        .to_string();
    let mut quote = swap.quote.clone();
    for total in [total, u64::MAX] {
        quote["total_sat"] = json!(total.to_string());
        let quote: Quote = serde_json::from_value(quote.clone()).unwrap();
        let checked = check_invoice(&open, &quote, Network::Regtest, &hash, NOW_S);
        refused(checked, "another amount");
    }
    // An invoice that names no expiry lasts an hour from its timestamp.
    let late = check_contract_at(&swap.record(), &contract, TIP, NOW_S + 3_500, SEED, None);
    refused(late, "expired");
}

#[test]
fn a_swap_that_pays_no_one_else_pays_the_wallet_alone() {
    let swap = Swap::new();
    let cost = check_quote(&swap.quote.to_string(), None, &address(2)).unwrap();
    assert_eq!(cost.to_wallet_sat, swap.lockup() - cost.claim_fee_sat);
    let outputs = Outputs::new(None, &address(2), Network::Regtest).unwrap();
    let script = sample_script().unwrap();
    let tx = outputs
        .claim(OutPoint::null(), swap.lockup(), &script, 2, &swap.keys)
        .unwrap();
    assert_eq!(tx.output.len(), 1);
}

proptest::proptest! {
    #[test]
    fn a_lockup_sized_at_a_rate_pays_its_claim_at_that_rate(
        amount_sat in DUST_SAT..=2_100_000_000_000_000,
        rate in 0u64..=10_000,
    ) {
        let to = PubkySwapPayTo { amount_sat, ..pay_to() };
        let lockup = lockup_sat(&to, &address(2), rate, Network::Regtest).unwrap();
        let outputs = Outputs::new(Some((PAYEE, amount_sat)), &address(2), Network::Regtest).unwrap();
        let script = sample_script().unwrap();
        let (fee, rest) = outputs.split(&script, lockup, rate).unwrap();
        proptest::prop_assert_eq!(fee, outputs.vsize(&script) * rate.max(1));
        proptest::prop_assert_eq!(rest, DUST_SAT);
    }
}

#[test]
fn a_quote_is_priced_and_a_wrong_or_costly_one_refused() {
    let swap = Swap::new();
    let check = |quote: &Value| check_quote(&quote.to_string(), Some(&pay_to()), &address(2));
    let cost = check(&swap.quote).unwrap();
    assert_eq!(cost.debit_sat, swap.lockup() + 500);
    assert_eq!(cost.total_fee_sat, 500 + cost.claim_fee_sat);
    assert_eq!(
        cost.to_wallet_sat,
        swap.lockup() - DELIVERED - cost.claim_fee_sat
    );

    let changed = |member: &str, value: Value| {
        let mut quote = swap.quote.clone();
        quote[member] = value;
        check(&quote)
    };
    refused(changed("total_sat", json!("1")), "not its amount and fees");
    refused(changed("fee_rate_sat_vb", json!(6)), "larger one");
    refused(changed("fee_rate_sat_vb", json!(u64::MAX)), "larger one");
    refused(changed("dir", json!("submarine")), "on-chain are supported");
    refused(changed("to", json!("btc-bitcoin-p2wpkh")), "mainnet");
    for to in [
        "btc-moon-p2wpkh",
        "btc-test-p2wpkh",
        "btc-regtest-",
        "btc-regtest-p2wsh",
    ] {
        refused(changed("to", json!(to)), "delivers to");
    }
    for profiles in [json!([]), json!(["taproot_boltz"])] {
        refused(changed("lock_profiles", profiles), "no p2wsh");
    }
    for blocks in [0, 71, 289, u64::MAX] {
        refused(
            changed("htlc_timeout_blocks", json!(blocks)),
            "out of bounds",
        );
    }
    // 144 blocks leave a claim its 36 with 102 confirmations, and not with 103.
    assert!(changed("required_confirmations", json!(102)).is_ok());
    refused(
        changed("required_confirmations", json!(103)),
        "out of bounds",
    );
    refused(changed("required_confirmations", json!(0)), "out of bounds");
    let mut costly = swap.quote.clone();
    costly["service_fee_sat"] = json!("9000");
    costly["total_sat"] = json!((swap.lockup() + 9_300).to_string());
    refused(check(&costly), "more than");
}

#[test]
fn a_lockup_too_small_or_on_mainnet_is_not_asked_for() {
    let dust = PubkySwapPayTo {
        amount_sat: DUST_SAT - 1,
        ..pay_to()
    };
    refused(
        lockup_sat(&dust, &address(2), 1, Network::Regtest),
        "too little",
    );
    refused(
        lockup_sat(&pay_to(), &address(2), 1, Network::Bitcoin),
        "mainnet",
    );
}

#[test]
fn the_claim_pays_the_payee_exactly_and_the_rest_to_the_wallet() {
    let swap = Swap::new();
    let provider = PublicKey::from_str(swap.contract["provider_pubkey"].as_str().unwrap()).unwrap();
    let (hash, claim_key) = (&swap.keys.payment_hash, &swap.keys.claim_pubkey);
    let script = lock_script(hash, claim_key, &provider, TIMEOUT);
    let wallet = address(2);
    let outputs = Outputs::new(Some((PAYEE, DELIVERED)), &wallet, Network::Regtest).unwrap();
    // A lockup may hold more than agreed: the wallet gets it.
    let value = swap.lockup() + 1_000;
    let tx = outputs
        .claim(OutPoint::null(), value, &script, 2, &swap.keys)
        .unwrap();
    assert_eq!(tx.output.len(), 2);
    assert_eq!(tx.output[0].value.to_sat(), DELIVERED);
    let fee = value - tx.output.iter().map(|o| o.value.to_sat()).sum::<u64>();
    let vsize = tx.vsize() as u64;
    assert!(
        fee >= 2 * vsize && fee <= 2 * (vsize + 2),
        "{fee} for {vsize}"
    );
    // At a rate past the budget, the wallet's output stays above dust.
    let (_, rest) = outputs.split(&script, value, u64::MAX).unwrap();
    assert_eq!(rest, DUST_SAT);
    refused(outputs.split(&script, DELIVERED + DUST_SAT, 1), "no fee");
}

fn standing(record: Value, facts: PubkySwapClaimFacts, saved: Option<&SavedClaim>) -> Standing {
    standing_of(&Record::parse(&record.to_string()).unwrap(), &facts, saved)
}

/// The step for a lockup at `height` with `tip`, required 2 confirmations.
fn step(standing: Standing, height: i32, tip: u32) -> Next {
    let swap = Swap::new();
    let spk = swap.lockup_spk();
    let terms = Terms {
        lockup_spk: &spk,
        min_sat: swap.lockup(),
        payment_hash: &swap.keys.payment_hash,
        timeout: TIMEOUT,
        required: 2,
        pay_to: None,
    };
    next(
        &terms,
        standing,
        tip,
        &[(height, swap.funding(swap.lockup()))],
    )
}

#[test]
fn a_first_claim_waits_for_confirmations_and_stops_near_the_timeout() {
    let first = Standing::default();
    assert!(matches!(
        step(first, 0, TIP),
        Next::Report(PubkySwapDispatchState::AwaitingLockup {
            funding_txid: Some(_),
            confirmations: 0,
            required: 2
        })
    ));
    assert!(matches!(step(first, 999, TIP), Next::Claim { .. }));
    assert!(matches!(step(first, 999, TIMEOUT - 7), Next::Claim { .. }));
    let too_late = Next::Report(PubkySwapDispatchState::TooLate {
        timeout_block_height: TIMEOUT,
    });
    assert_eq!(step(first, 999, TIMEOUT - 6), too_late);
}

#[test]
fn a_preimage_that_may_be_public_is_claimed_past_the_window() {
    let settled = PubkySwapClaimFacts {
        payment_settled: true,
        ..Default::default()
    };
    let lost = PubkySwapClaimFacts {
        claim_may_be_lost: true,
        ..Default::default()
    };
    let other_app = json!({ "observed": { "claim_txid": "aa" } });
    for standing in [
        standing(json!({}), settled, None),
        standing(json!({}), lost, None),
        standing(other_app, Default::default(), None),
    ] {
        assert!(matches!(step(standing, 999, TIMEOUT), Next::Claim { .. }));
        // It still waits for the lockup, which could be replaced.
        assert!(matches!(
            step(standing, 0, TIMEOUT),
            Next::Report(PubkySwapDispatchState::AwaitingLockup { .. })
        ));
    }
    // This device's own claim, named in the record and never sent, keeps the window.
    let mut saved = SavedClaim {
        txid: "aa".into(),
        tx_hex: String::new(),
        published: false,
        other_claim: false,
        unsent: vec!["bb".into()],
    };
    let own = json!({ "observed": { "claim_txid": "aa" } });
    // So does one it signed before and replaced.
    for own in [own.clone(), json!({ "observed": { "claim_txid": "bb" } })] {
        let unsent = standing(own, Default::default(), Some(&saved));
        assert!(matches!(
            step(unsent, 999, TIMEOUT - 6),
            Next::Report(PubkySwapDispatchState::TooLate { .. })
        ));
    }
    saved.published = true;
    let sent = standing(own.clone(), Default::default(), Some(&saved));
    assert!(matches!(step(sent, 0, TIMEOUT), Next::Claim { .. }));
    // It can still pay the payee, so a payment that failed back doesn't end it.
    let returned = PubkySwapClaimFacts {
        payment_failed: true,
        ..Default::default()
    };
    let sent = standing(own, returned, Some(&saved));
    assert!(matches!(step(sent, 999, TIP), Next::Claim { .. }));
}

#[test]
fn a_returned_payment_or_a_doubtful_record_stops_a_first_claim() {
    let returned = standing(json!({ "failed_back": true }), Default::default(), None);
    let state = Next::Report(PubkySwapDispatchState::PaymentReturned);
    assert_eq!(step(returned, 999, TIP), state);
    let failed = PubkySwapClaimFacts {
        payment_failed: true,
        ..Default::default()
    };
    assert_eq!(step(standing(json!({}), failed, None), 999, TIP), state);
    let copies = PubkySwapClaimFacts {
        record_in_doubt: true,
        ..Default::default()
    };
    let ask = Next::Report(PubkySwapDispatchState::NeedsConfirmation);
    assert_eq!(step(standing(json!({}), copies, None), 999, TIP), ask);
    for flag in ["uploaded", "recovered", "disputed"] {
        let doubt = standing(json!({ flag: true }), Default::default(), None);
        let ask = Next::Report(PubkySwapDispatchState::NeedsConfirmation);
        assert_eq!(step(doubt, 999, TIP), ask);
        // Also past the window, which a claim the user knows of lifts.
        assert_eq!(step(doubt, 999, TIMEOUT - 6), ask);
        for lost in [false, true] {
            let answered = PubkySwapClaimFacts {
                user_confirmed: true,
                claim_may_be_lost: lost,
                ..Default::default()
            };
            let next = step(
                standing(json!({ flag: true }), answered, None),
                999,
                TIMEOUT - 6,
            );
            assert_eq!(matches!(next, Next::Claim { .. }), lost);
        }
        let confirmed = PubkySwapClaimFacts {
            user_confirmed: true,
            ..Default::default()
        };
        let confirmed = standing(json!({ flag: true }), confirmed, None);
        assert!(matches!(step(confirmed, 999, TIP), Next::Claim { .. }));
    }
}

#[test]
fn the_claim_pays_only_the_payees_verified_output() {
    let payee = |record: Value, verified: Option<PubkySwapPayTo>| {
        let record = Record::parse(&record.to_string()).unwrap();
        payee_of(&record, verified.as_ref(), Network::Regtest)
            .map(|payee| payee.map(|(a, sat)| (a.to_string(), sat)))
    };
    let mut record = Swap::new().record;
    let exact = Some((PAYEE.to_string(), DELIVERED));
    let to = |address: String, amount_sat| {
        Some(PubkySwapPayTo {
            address,
            amount_sat,
        })
    };
    for same in [PAYEE.to_string(), PAYEE.to_uppercase()] {
        assert_eq!(payee(record.clone(), to(same, DELIVERED)).unwrap(), exact);
    }
    let others = [
        to(address(4), DELIVERED),
        to(PAYEE.into(), DELIVERED - 1),
        to(PAYEE.into(), DELIVERED + 1),
        None,
    ];
    for other in others {
        refused(payee(record.clone(), other), "verified one");
    }
    record["user_resolved"] = json!(true);
    assert_eq!(payee(record, None).unwrap(), None);
    assert_eq!(
        payee(json!({ "paykit": { "attempt_id": null } }), None).unwrap(),
        None
    );
    refused(
        payee(json!({ "paykit": { "attempt_id": "AA" } }), None),
        "no output",
    );
}

/// The chain a loopback Electrum server shows.
#[derive(Default)]
pub(crate) struct Chain {
    pub(crate) tip: u32,
    pub(crate) history: Vec<(i32, Transaction)>,
    pub(crate) sent: Vec<String>,
    pub(crate) refuse: bool,
    /// Wipes the wallet once, when an advance asks for the tip: it has loaded its claim then.
    pub(crate) wipe: bool,
}

pub(crate) fn electrum_server(chain: Arc<Mutex<Chain>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("tcp://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let chain = chain.clone();
            std::thread::spawn(move || {
                let mut out = stream.try_clone().unwrap();
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let call: Value = serde_json::from_str(&line).unwrap();
                    let mut chain = chain.lock().unwrap();
                    let result = match call["method"].as_str().unwrap() {
                        "blockchain.headers.subscribe" => {
                            if std::mem::take(&mut chain.wipe) {
                                crate::modules::pubky_swaps::wipe().unwrap();
                            }
                            json!({ "height": chain.tip, "hex": "00".repeat(80) })
                        }
                        "blockchain.scripthash.get_history" => chain
                            .history
                            .iter()
                            .map(|(height, tx)| {
                                json!({ "height": height, "tx_hash": tx.compute_txid() })
                            })
                            .collect(),
                        "blockchain.transaction.get" => {
                            let txid = call["params"][0].as_str().unwrap();
                            let mut txs = chain.history.iter().map(|(_, tx)| tx);
                            let tx = txs.find(|tx| tx.compute_txid().to_string() == txid);
                            json!(serialize_hex(tx.unwrap()))
                        }
                        "blockchain.transaction.broadcast" if chain.refuse => Value::Null,
                        "blockchain.transaction.broadcast" => {
                            let raw = call["params"][0].as_str().unwrap().to_string();
                            let tx: Transaction = deserialize_hex(&raw).unwrap();
                            chain.sent.push(raw);
                            json!(tx.compute_txid())
                        }
                        _ => json!(["test", "1.4"]),
                    };
                    let mut reply = json!({ "jsonrpc": "2.0", "id": call["id"] });
                    if result.is_null() {
                        reply["error"] = json!({ "code": 1, "message": "refused" });
                    } else {
                        reply["result"] = result;
                    }
                    if writeln!(out, "{reply}").is_err() {
                        break;
                    }
                }
            });
        }
    });
    url
}

/// A wallet with its own store and a loopback chain that holds the swap's lockup.
struct Wallet {
    base: PathBuf,
    chain: Arc<Mutex<Chain>>,
    electrum_url: String,
}

impl Wallet {
    fn new(swap: &Swap) -> Self {
        let base = std::env::temp_dir().join(format!("pubky-swaps-{}", uuid::Uuid::new_v4()));
        store::init(base.to_str().unwrap()).unwrap();
        let chain = Arc::new(Mutex::new(Chain {
            tip: TIP,
            history: vec![(999, swap.funding(swap.lockup()))],
            ..Default::default()
        }));
        Self {
            base,
            electrum_url: electrum_server(chain.clone()),
            chain,
        }
    }

    fn chain(&self) -> std::sync::MutexGuard<'_, Chain> {
        self.chain.lock().unwrap()
    }

    fn advance(
        &self,
        swap: &Swap,
        payout: u8,
        facts: PubkySwapClaimFacts,
    ) -> PubkySwapDispatchState {
        self.try_advance(swap, payout, facts).unwrap()
    }

    fn try_advance(
        &self,
        swap: &Swap,
        payout: u8,
        facts: PubkySwapClaimFacts,
    ) -> Result<PubkySwapDispatchState, PubkySwapError> {
        let request = AdvanceRequest {
            record: swap.record(),
            facts,
            pay_to: Some(pay_to()),
            payout_address: address(payout),
            electrum_url: self.electrum_url.clone(),
            mnemonic: SEED.into(),
            bip39_passphrase: None,
        };
        advance_blocking(&request, store::wipe_count())
    }

    /// The txid the next call asks the app to record.
    fn commits(&self, swap: &Swap, payout: u8) -> String {
        match self.advance(swap, payout, Default::default()) {
            PubkySwapDispatchState::CommitClaim { txid } => txid,
            other => panic!("expected a claim to record, got {other:?}"),
        }
    }
}

impl Drop for Wallet {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

#[test]
#[serial_test::serial(pubky_swaps_store)]
fn a_claim_goes_out_only_once_the_record_names_it() {
    let mut swap = Swap::new();
    let wallet = Wallet::new(&swap);
    let advance = |swap: &Swap| wallet.advance(swap, 2, held());
    let txid = wallet.commits(&swap, 2);
    // Another address of the wallet doesn't change a claim the record may name already.
    assert_eq!(wallet.commits(&swap, 5), txid);
    // The Dispatch claim alone isn't enough.
    let unrecorded = PubkySwapDispatchState::CommitClaim { txid: txid.clone() };
    assert_eq!(advance(&swap), unrecorded);
    assert!(wallet.chain().sent.is_empty());

    swap.record["observed"] = json!({ "claim_txid": txid });
    // A refusal of the only attempt leaves the preimage private.
    wallet.chain().refuse = true;
    let pending = PubkySwapDispatchState::ClaimPending { txid: txid.clone() };
    assert_eq!(advance(&swap), pending);
    let saved = SavedClaim::load(&swap.keys.payment_hash).unwrap().unwrap();
    assert!(!saved.published);

    wallet.chain().refuse = false;
    let broadcast = PubkySwapDispatchState::ClaimBroadcast { txid: txid.clone() };
    assert_eq!(advance(&swap), broadcast);
    let claim: Transaction = deserialize_hex(&wallet.chain().sent[0]).unwrap();
    assert_eq!(claim.compute_txid().to_string(), txid);

    // Dropped from the mempool past the window, the same claim goes out again, and a server that
    // refuses it now doesn't make it private.
    wallet.chain().tip = TIMEOUT + 1;
    wallet.chain().refuse = true;
    assert_eq!(advance(&swap), pending);
    wallet.chain().refuse = false;
    assert_eq!(advance(&swap), broadcast);
    assert_eq!(wallet.chain().sent.len(), 2);
    let evidence_ref = blake3::hash(&serialize(&claim)).as_bytes().to_vec();
    wallet.chain().history.push((TIP as i32 + 1, claim));
    let claimed = PubkySwapDispatchState::Claimed {
        txid,
        confirmations: 145,
        paid_payee: Some(true),
        evidence_ref,
    };
    assert_eq!(advance(&swap), claimed);
}

#[test]
#[serial_test::serial(pubky_swaps_store)]
fn a_claim_the_record_names_already_waits_for_the_apps_own_dispatch_claim() {
    let mut swap = Swap::new();
    let first = Wallet::new(&swap);
    let txid = first.commits(&swap, 2);
    swap.record["observed"] = json!({ "claim_txid": txid });
    // A restored device has no file of the claim and signs the same one.
    let restored = Wallet::new(&swap);
    assert!(SavedClaim::load(&swap.keys.payment_hash).unwrap().is_none());
    // Asked again after a stop: the first answer proves nothing.
    for _ in 0..2 {
        assert_eq!(restored.commits(&swap, 2), txid);
    }
    assert!(restored.chain().sent.is_empty());
    let broadcast = PubkySwapDispatchState::ClaimBroadcast { txid };
    assert_eq!(restored.advance(&swap, 2, held()), broadcast);
}

#[test]
fn a_confirmed_claim_says_whether_it_paid_the_payee() {
    let swap = Swap::new();
    let spk = swap.lockup_spk();
    let script = sample_script().unwrap();
    // Listed after one in the mempool, the lockup in a block still counts.
    let funding = swap.funding(swap.lockup());
    let mut unconfirmed = funding.clone();
    unconfirmed.lock_time = LockTime::from_consensus(1);
    let outpoint = OutPoint::new(funding.compute_txid(), 1);
    let paid_payee = |payee: Option<(&str, u64)>, pay_to| {
        let outputs = Outputs::new(payee, &address(2), Network::Regtest).unwrap();
        let claim = outputs.claim(outpoint, swap.lockup(), &script, 1, &swap.keys);
        let terms = Terms {
            lockup_spk: &spk,
            min_sat: swap.lockup(),
            payment_hash: &swap.keys.payment_hash,
            timeout: TIMEOUT,
            required: 2,
            pay_to,
        };
        let history = [
            (0, unconfirmed.clone()),
            (999, funding.clone()),
            (1_000, claim.unwrap()),
        ];
        match next(&terms, Standing::default(), 1_005, &history) {
            Next::Report(PubkySwapDispatchState::Claimed {
                confirmations: 6,
                paid_payee,
                ..
            }) => paid_payee,
            other => panic!("expected a final claim, got {other:?}"),
        }
    };
    let payee = parse_address(PAYEE, Network::Regtest).unwrap();
    let verified = |sat| Some((payee.script_pubkey(), sat));
    let paying = Some((PAYEE, DELIVERED));
    assert_eq!(paid_payee(paying, verified(DELIVERED)), Some(true));
    assert_eq!(paid_payee(paying, verified(DELIVERED + 1)), Some(false));
    assert_eq!(paid_payee(None, verified(DELIVERED)), Some(false));
    assert_eq!(paid_payee(paying, None), None);
}

#[test]
#[serial_test::serial(pubky_swaps_store)]
fn a_claim_goes_out_unrecorded_only_while_the_dispatch_is_unreachable() {
    let swap = Swap::new();
    let wallet = Wallet::new(&swap);
    wallet.commits(&swap, 2);
    let offline = PubkySwapClaimFacts {
        dispatch_unreachable: true,
        ..Default::default()
    };
    let state = wallet.advance(&swap, 2, offline);
    assert!(matches!(
        state,
        PubkySwapDispatchState::ClaimBroadcast { .. }
    ));
    assert_eq!(wallet.chain().sent.len(), 1);
}

/// A wipe during an advance: a claim that may go out still does, one that no record names stays
/// unsent, and neither is written back.
#[test]
#[serial_test::serial(pubky_swaps_store)]
fn a_wipe_during_an_advance_keeps_the_claim_going_and_the_store_empty() {
    let offline = PubkySwapClaimFacts {
        dispatch_unreachable: true,
        ..Default::default()
    };
    for (named, facts, goes_out) in [
        (true, held(), true),
        (false, offline, true),
        (false, Default::default(), false),
    ] {
        let mut swap = Swap::new();
        let wallet = Wallet::new(&swap);
        if named {
            let txid = wallet.commits(&swap, 2);
            swap.record["observed"] = json!({ "claim_txid": txid });
        }
        wallet.chain().wipe = true;
        let state = wallet.try_advance(&swap, 2, facts);
        if goes_out {
            assert!(matches!(
                state,
                Ok(PubkySwapDispatchState::ClaimBroadcast { .. })
            ));
        } else {
            refused(state, "the wallet was wiped");
        }
        assert_eq!(wallet.chain().sent.len(), usize::from(goes_out));
        let left = std::fs::read_dir(store::dir().unwrap()).unwrap().count();
        assert_eq!(left, 0);
    }
}

/// Keeps every worker of the shared runtime busy, so a task handed to it waits until what this
/// returns is dropped.
fn busy_runtime() -> Vec<std::sync::mpsc::Sender<()>> {
    let runtime = crate::ffi_guard::runtime().unwrap();
    let (started, all_started) = std::sync::mpsc::channel();
    let workers = 0..runtime.metrics().num_workers();
    let release: Vec<_> = workers
        .map(|_| {
            let (release, released) = std::sync::mpsc::channel();
            let started = started.clone();
            runtime.spawn(async move {
                started.send(()).unwrap();
                let _ = released.recv();
            });
            release
        })
        .collect();
    for _ in &release {
        all_started.recv_timeout(Duration::from_secs(30)).unwrap();
    }
    release
}

/// A wipe after the app's call and before the runtime gets to it. The call holds all it needs to
/// sign the claim again, so it used to save it into the emptied store.
#[tokio::test]
#[serial_test::serial(pubky_swaps_store)]
async fn a_call_made_before_a_wipe_and_run_after_it_saves_nothing() {
    let swap = Swap::new();
    let wallet = Wallet::new(&swap);
    let call = crate::pubky_swaps_dispatch_advance(
        swap.record(),
        Default::default(),
        Some(pay_to()),
        address(2),
        wallet.electrum_url.clone(),
        SEED.into(),
        None,
    );
    tokio::pin!(call);

    let busy = busy_runtime();
    tokio::select! {
        biased;
        _ = &mut call => panic!("the runtime was busy"),
        _ = std::future::ready(()) => {}
    }
    crate::modules::pubky_swaps::wipe().unwrap();
    drop(busy);

    let state = tokio::time::timeout(Duration::from_secs(30), call).await;
    refused(state.expect("still running"), "the wallet was wiped");
    let left = std::fs::read_dir(store::dir().unwrap()).unwrap().count();
    assert_eq!(left, 0);
}

/// Tells when the runtime is done with a call.
struct Done(std::sync::mpsc::Sender<()>);

impl std::task::Wake for Done {
    fn wake(self: Arc<Self>) {
        let _ = self.0.send(());
    }
}

/// The app may get to a call's result only long after the runtime was done with it. The claim it is
/// asked to record used to be gone by then, also after a wipe that failed on another file, or a
/// later call had signed another in its place.
#[test]
#[serial_test::serial(pubky_swaps_store)]
fn a_claim_deleted_before_the_app_gets_its_id_is_not_handed_out() {
    use std::future::Future;
    use std::task::{Context, Poll};

    for (end, why) in [
        ("none", ""),
        ("wipe", "the wallet was wiped"),
        ("failed wipe", "the swap's file was deleted"),
        ("failed wipe and retry", "the swap's claim was replaced"),
    ] {
        let swap = Swap::new();
        let wallet = Wallet::new(&swap);
        let mut call = Box::pin(crate::pubky_swaps_dispatch_advance(
            swap.record(),
            Default::default(),
            Some(pay_to()),
            address(2),
            wallet.electrum_url.clone(),
            SEED.into(),
            None,
        ));
        let (done, runtime_done) = std::sync::mpsc::channel();
        let waker = std::task::Waker::from(Arc::new(Done(done)));
        let mut context = Context::from_waker(&waker);
        assert!(call.as_mut().poll(&mut context).is_pending());
        runtime_done.recv_timeout(Duration::from_secs(30)).unwrap();

        let claim = SavedClaim::path(&swap.keys.payment_hash).unwrap();
        assert!(claim.exists());
        match end {
            "wipe" => crate::modules::pubky_swaps::wipe().unwrap(),
            "failed wipe" => std::fs::remove_file(&claim).unwrap(),
            "failed wipe and retry" => {
                std::fs::remove_file(&claim).unwrap();
                wallet.commits(&swap, 5);
            }
            _ => {}
        }

        let Poll::Ready(state) = call.as_mut().poll(&mut context) else {
            panic!("still running");
        };
        if end == "none" {
            assert!(matches!(
                state,
                Ok(PubkySwapDispatchState::CommitClaim { .. })
            ));
        } else {
            refused(state, why);
        }
    }
}

#[test]
#[serial_test::serial(pubky_swaps_store)]
fn another_devices_claim_counts_as_sent_after_this_one_replaces_it() {
    // Also where this device had signed its own before the other's showed up.
    for signed_before in [false, true] {
        let mut swap = Swap::new();
        let wallet = Wallet::new(&swap);
        if signed_before {
            wallet.commits(&swap, 2);
        }
        wallet.chain().tip = TIMEOUT - 1;
        swap.record["observed"] = json!({ "claim_txid": "aa".repeat(32) });
        let txid = wallet.commits(&swap, 2);
        swap.record["observed"] = json!({ "claim_txid": txid });
        let broadcast = PubkySwapDispatchState::ClaimBroadcast { txid };
        assert_eq!(wallet.advance(&swap, 2, held()), broadcast);
    }
}

#[test]
#[serial_test::serial(pubky_swaps_store)]
fn a_replaced_lockup_gets_a_new_claim_and_keeps_the_window() {
    let mut swap = Swap::new();
    let wallet = Wallet::new(&swap);
    let first = wallet.commits(&swap, 2);
    swap.record["observed"] = json!({ "claim_txid": first });
    let mut funding = swap.funding(swap.lockup());
    funding.output[0].value = Amount::from_sat(701);
    wallet.chain().history = vec![(999, funding)];
    let second = wallet.commits(&swap, 2);
    assert_ne!(first, second);
    // The record still names the first, which was never sent.
    wallet.chain().tip = TIMEOUT - 6;
    let too_late = PubkySwapDispatchState::TooLate {
        timeout_block_height: TIMEOUT,
    };
    assert_eq!(wallet.advance(&swap, 2, Default::default()), too_late);
}

#[test]
#[serial_test::serial(pubky_swaps_store)]
fn a_payment_cannot_have_both_settled_and_failed_back() {
    let mut swap = Swap::new();
    let wallet = Wallet::new(&swap);
    let facts = |payment_failed| PubkySwapClaimFacts {
        payment_settled: true,
        payment_failed,
        ..Default::default()
    };
    refused(
        wallet.try_advance(&swap, 2, facts(true)),
        "both settled and failed",
    );
    swap.record["failed_back"] = json!(true);
    refused(
        wallet.try_advance(&swap, 2, facts(false)),
        "both settled and failed",
    );
}

#[test]
fn a_refund_and_a_missing_lockup_are_told_apart() {
    let swap = Swap::new();
    let spk = swap.lockup_spk();
    let terms = Terms {
        lockup_spk: &spk,
        min_sat: swap.lockup(),
        payment_hash: &swap.keys.payment_hash,
        timeout: TIMEOUT,
        required: 2,
        pay_to: None,
    };
    let funding = swap.funding(swap.lockup());
    let mut refund = swap.funding(1);
    refund.input[0].previous_output = OutPoint::new(funding.compute_txid(), 1);
    let state = PubkySwapDispatchState::Refunded {
        txid: refund.compute_txid().to_string(),
        confirmations: 0,
        evidence_ref: blake3::hash(&serialize(&refund)).as_bytes().to_vec(),
    };
    let history = [(999, funding), (0, refund)];
    let first = Standing::default();
    assert_eq!(next(&terms, first, TIP, &history), Next::Report(state));
    // Less than agreed is no lockup.
    let short = [(999, swap.funding(swap.lockup() - 1))];
    let none = PubkySwapDispatchState::NoLockup {
        timeout_block_height: TIMEOUT,
    };
    assert_eq!(next(&terms, first, TIMEOUT, &short), Next::Report(none));
}
