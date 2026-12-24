use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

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

fn address(byte: u8) -> String {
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
    let cases: [(&str, Value, &str); 8] = [
        ("quote_id", json!("other"), "not of one swap"),
        ("swap_id", json!("../x"), "not a UUID"),
        ("lock_profile", json!("taproot_boltz"), "P2WSH"),
        ("onchain_amount_sat", json!("1"), "quoted amount"),
        ("timeout_block_height", json!(TIMEOUT + 1), "lock is not"),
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
    refused(changed("to", json!("btc-moon-p2wpkh")), "delivers to");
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
        seen: false,
    };
    let own = json!({ "observed": { "claim_txid": "aa" } });
    let unsent = standing(own.clone(), Default::default(), Some(&saved));
    assert!(matches!(
        step(unsent, 999, TIMEOUT - 6),
        Next::Report(PubkySwapDispatchState::TooLate { .. })
    ));
    saved.published = true;
    let sent = standing(own, Default::default(), Some(&saved));
    assert!(matches!(step(sent, 0, TIMEOUT), Next::Claim { .. }));
}

#[test]
fn a_returned_payment_or_a_doubtful_record_stops_a_first_claim() {
    let returned = standing(json!({ "failed_back": true }), Default::default(), None);
    let state = Next::Report(PubkySwapDispatchState::PaymentReturned);
    assert_eq!(step(returned, 999, TIP), state);
    for flag in ["uploaded", "recovered", "disputed"] {
        let doubt = standing(json!({ flag: true }), Default::default(), None);
        let ask = Next::Report(PubkySwapDispatchState::NeedsConfirmation);
        assert_eq!(step(doubt, 999, TIP), ask);
        let confirmed = PubkySwapClaimFacts {
            user_confirmed: true,
            ..Default::default()
        };
        let confirmed = standing(json!({ flag: true }), confirmed, None);
        assert!(matches!(step(confirmed, 999, TIP), Next::Claim { .. }));
    }
}

#[test]
fn the_claim_pays_only_the_payees_verified_address() {
    let payee = |record: Value, address: Option<&str>| {
        let record = Record::parse(&record.to_string()).unwrap();
        payee_of(&record, address).map(|payee| payee.map(|(a, sat)| (a.to_string(), sat)))
    };
    let mut record = Swap::new().record;
    let exact = Some((PAYEE.to_string(), DELIVERED));
    assert_eq!(payee(record.clone(), Some(PAYEE)).unwrap(), exact);
    refused(payee(record.clone(), Some(&address(4))), "verified address");
    refused(payee(record.clone(), None), "verified address");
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
struct Chain {
    tip: u32,
    history: Vec<(i32, Transaction)>,
    sent: Vec<String>,
    refuse: bool,
}

fn electrum_server(chain: Arc<Mutex<Chain>>) -> String {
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

#[test]
#[serial_test::serial(pubky_swaps_store)]
fn a_claim_goes_out_only_once_the_record_names_it() {
    let base = std::env::temp_dir().join(format!("pubky-swaps-{}", uuid::Uuid::new_v4()));
    store::init(base.to_str().unwrap()).unwrap();
    let mut swap = Swap::new();
    let chain = Arc::new(Mutex::new(Chain {
        tip: TIP,
        history: vec![(999, swap.funding(swap.lockup()))],
        ..Default::default()
    }));
    let electrum_url = electrum_server(chain.clone());
    let advance = |swap: &Swap, payout: u8| {
        advance_blocking(&AdvanceRequest {
            record: swap.record(),
            facts: Default::default(),
            payee_address: Some(PAYEE.into()),
            payout_address: address(payout),
            electrum_url: electrum_url.clone(),
            mnemonic: SEED.into(),
            bip39_passphrase: None,
        })
        .unwrap()
    };
    let PubkySwapDispatchState::CommitClaim { txid } = advance(&swap, 2) else {
        panic!("the first call only signs");
    };
    // Another address of the wallet doesn't change a claim the record may name already.
    let commit = PubkySwapDispatchState::CommitClaim { txid: txid.clone() };
    assert_eq!(advance(&swap, 5), commit);
    assert!(chain.lock().unwrap().sent.is_empty());

    swap.record["observed"] = json!({ "claim_txid": txid });
    // A refusal of the only attempt leaves the preimage private.
    chain.lock().unwrap().refuse = true;
    let pending = PubkySwapDispatchState::ClaimPending { txid: txid.clone() };
    assert_eq!(advance(&swap, 2), pending);
    let saved = SavedClaim::load(&swap.keys.payment_hash).unwrap().unwrap();
    assert!(!saved.published);

    chain.lock().unwrap().refuse = false;
    let broadcast = PubkySwapDispatchState::ClaimBroadcast { txid: txid.clone() };
    assert_eq!(advance(&swap, 2), broadcast);
    let claim: Transaction = deserialize_hex(&chain.lock().unwrap().sent[0]).unwrap();
    assert_eq!(claim.compute_txid().to_string(), txid);

    // Dropped from the mempool past the window, the same claim goes out again.
    chain.lock().unwrap().tip = TIMEOUT + 1;
    assert_eq!(advance(&swap, 2), broadcast);
    assert_eq!(chain.lock().unwrap().sent.len(), 2);
    chain.lock().unwrap().history.push((TIP as i32 + 1, claim));
    let claimed = PubkySwapDispatchState::Claimed {
        txid,
        confirmations: 145,
    };
    assert_eq!(advance(&swap, 2), claimed);
    let _ = std::fs::remove_dir_all(base);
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
    };
    let funding = swap.funding(swap.lockup());
    let mut refund = swap.funding(1);
    refund.input[0].previous_output = OutPoint::new(funding.compute_txid(), 1);
    let state = PubkySwapDispatchState::Refunded {
        txid: refund.compute_txid().to_string(),
        confirmations: 0,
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
