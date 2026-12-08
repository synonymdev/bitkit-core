//! Set BITCOIN_CLI to a bitcoin-cli executable or wrapper for a fresh disposable regtest node.

use std::process::Command;
use std::str::FromStr;

use bitcoin::consensus::encode::{deserialize_hex, serialize_hex};
use bitcoin::{Address, Amount, Block, Denomination, Network, OutPoint, Transaction};
use swap_common::htlc::build_htlc_script;

use super::{claim_tx, fees::ClaimFees, keys};

fn cli(args: &[&str]) -> String {
    let output = Command::new(std::env::var_os("BITCOIN_CLI").expect("set BITCOIN_CLI"))
        .args(["-regtest", "-rpcwait", "-rpcwaittimeout=30"])
        .args(args)
        .output()
        .expect("run bitcoin-cli");
    assert!(
        output.status.success(),
        "bitcoin-cli failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn address() -> Address {
    Address::from_str(&cli(&[
        "-rpcwallet=rbf-test",
        "getnewaddress",
        "",
        "bech32",
    ]))
    .unwrap()
    .require_network(Network::Regtest)
    .unwrap()
}

#[test]
#[ignore = "mines blocks on a fresh disposable Bitcoin Core regtest node"]
fn replacement_claim_confirms_the_exact_payee_amount() {
    const DELIVERED_SAT: u64 = 20_000;
    const TIMEOUT: u32 = 245;
    const SEED: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    let info: serde_json::Value = serde_json::from_str(&cli(&["getblockchaininfo"])).unwrap();
    assert_eq!(info["chain"], "regtest");
    assert_eq!(info["blocks"], 0, "use a fresh regtest node");
    cli(&["createwallet", "rbf-test"]);
    let miner = address().to_string();
    cli(&["generatetoaddress", "101", &miner]);

    let keys = keys::swap_keys(SEED, None, &keys::new_index()).unwrap();
    let refund = keys::swap_keys(SEED, None, &keys::new_index()).unwrap();
    let redeem = build_htlc_script(
        &keys.payment_hash,
        &keys.claim_pubkey,
        &refund.claim_pubkey,
        TIMEOUT,
    );
    let htlc = Address::p2wsh(&redeem, Network::Regtest);
    let destination = address().script_pubkey();
    let change_address = address();
    let change = change_address.script_pubkey();
    let mut fees = ClaimFees {
        change_address: change_address.to_string(),
        initial_rate: 2,
        last: None,
    };
    let size = claim_tx::vsize(&redeem, &destination, &change);
    let budget = fees.reserve(DELIVERED_SAT, size, &change).unwrap();
    let lock_sat = DELIVERED_SAT + budget;
    let funding_id = cli(&[
        "-rpcwallet=rbf-test",
        "sendtoaddress",
        &htlc.to_string(),
        &Amount::from_sat(lock_sat).to_string_in(Denomination::Bitcoin),
    ]);
    let funding: Transaction = deserialize_hex(&cli(&["getrawtransaction", &funding_id])).unwrap();
    let vout = funding
        .output
        .iter()
        .position(|out| out.script_pubkey == htlc.script_pubkey() && out.value.to_sat() == lock_sat)
        .unwrap();
    let outpoint = OutPoint::new(funding.compute_txid(), vout as u32);
    cli(&["generatetoaddress", "1", &miner]);

    let check_outputs = |tx: &Transaction, fee| {
        let paid = |script: &bitcoin::Script| {
            tx.output
                .iter()
                .filter(|out| out.script_pubkey.as_script() == script)
                .map(|out| out.value.to_sat())
                .sum::<u64>()
        };
        assert_eq!(paid(&destination), DELIVERED_SAT);
        assert_eq!(paid(&change), budget - fee);
    };
    let broadcast = |fee| {
        let tx = claim_tx::build(
            outpoint,
            lock_sat,
            &redeem,
            &destination,
            DELIVERED_SAT,
            &change,
            fee,
            &keys,
        )
        .unwrap();
        check_outputs(&tx, fee);
        let txid = tx.compute_txid().to_string();
        assert_eq!(cli(&["sendrawtransaction", &serialize_hex(&tx)]), txid);
        let pool: Vec<String> = serde_json::from_str(&cli(&["getrawmempool"])).unwrap();
        assert_eq!(pool.as_slice(), std::slice::from_ref(&txid));
        txid
    };
    let tip: u32 = cli(&["getblockcount"]).parse().unwrap();
    let first = fees
        .next(budget, size, &change, tip, TIMEOUT, Some(2), false)
        .unwrap();
    assert_eq!(first.fee_sat, 2 * size);
    fees.last = Some(first);
    let original = broadcast(first.fee_sat);

    let saved = serde_json::to_vec(&fees).unwrap();
    let restored: ClaimFees = serde_json::from_slice(&saved).unwrap();
    assert_eq!(restored.change_address, change_address.to_string());
    assert_eq!(restored.last, Some(first));
    assert_eq!(
        restored
            .next(budget, size, &change, tip, TIMEOUT, Some(5), true)
            .unwrap(),
        first
    );

    // Mine an empty block so the original claim is still in the mempool at the new tip.
    cli(&["generateblock", &miner, "[]"]);
    let next_tip: u32 = cli(&["getblockcount"]).parse().unwrap();
    assert_eq!(next_tip, tip + 1);
    cli(&["getmempoolentry", &original]);
    let bumped = restored
        .next(budget, size, &change, next_tip, TIMEOUT, Some(5), true)
        .unwrap();
    assert_eq!(bumped.fee_sat, 5 * size);
    assert!(budget - bumped.fee_sat >= change.minimal_non_dust().to_sat());
    let replacement = broadcast(bumped.fee_sat);
    assert_ne!(original, replacement);

    let hashes: Vec<String> =
        serde_json::from_str(&cli(&["generatetoaddress", "1", &miner])).unwrap();
    let block: Block = deserialize_hex(&cli(&["getblock", &hashes[0], "0"])).unwrap();
    let confirmed = block
        .txdata
        .iter()
        .find(|tx| tx.compute_txid().to_string() == replacement)
        .unwrap();
    assert!(!block
        .txdata
        .iter()
        .any(|tx| tx.compute_txid().to_string() == original));
    check_outputs(confirmed, bumped.fee_sat);
}
