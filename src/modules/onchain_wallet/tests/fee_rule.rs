//! The fee rule, on random wallets and histories.
//!
//! The wallet never pays more than the rate it is asked for, and never hands out a
//! replacement a node would refuse for its fee. When a replacement needs more than the
//! rate asked for, the call fails with `ReplacementFeeTooLow` and the rate that does.
//!
//! Nothing here uses the code that builds a transaction or works out what a replacement
//! costs. Fees are counted from the transactions the wallet handed to the server, and
//! what a node asks of a replacement is found by trying every mempool a node can have.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bitcoin::{OutPoint, Transaction, Txid};

use super::super::errors::OnchainWalletError;
use super::super::types::*;
use super::super::wallet::OnchainWallet;
use super::send::*;
use super::support::*;

/// A small generator with a seed, so a failing history can be run again.
struct Dice(u64);

impl Dice {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn between(&mut self, low: u64, high: u64) -> u64 {
        low + self.next() % (high - low + 1)
    }
}

/// A transaction the wallet handed to the server.
struct Handed {
    tx: Transaction,
    fee: u64,
    /// Whether a node can have it: the server did not refuse it.
    in_network: bool,
}

/// What kind of transaction a call builds, for the most it may pay.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    /// Pays an amount. Without a change output, what would have been change too small to
    /// make goes to the fee.
    Payment,
    /// Sends everything: the fee is the rate and nothing else.
    Everything,
    /// A child that pays for its parents too. Its own rate is above the one asked for by
    /// design, so only what a node asks of it is checked.
    Child,
}

#[derive(Default)]
struct Model {
    handed: Vec<Handed>,
    by_txid: HashMap<Txid, usize>,
    kinds: HashMap<Txid, Kind>,
}

#[derive(Default, Debug)]
struct Seen {
    built: usize,
    replacements: usize,
    asked_again: usize,
    over_several: usize,
}

/// The most rivals the search below goes through: two to the power of it mempools.
const MOST_SEARCHED: usize = 16;

impl Model {
    /// The transactions a node may still hold: handed over and not refused, not confirmed,
    /// spending no coin a confirmed transaction spent, from parents of which the same
    /// holds.
    fn may_be_held(&self, chain: &FakeChain) -> Vec<usize> {
        let confirmed: Vec<bool> = self
            .handed
            .iter()
            .map(|handed| chain.is_confirmed(handed.tx.compute_txid()))
            .collect();
        let spent_for_good: HashSet<OutPoint> = self
            .handed
            .iter()
            .zip(&confirmed)
            .filter(|(_, confirmed)| **confirmed)
            .flat_map(|(handed, _)| inputs(&handed.tx))
            .collect();
        let mut held = Vec::new();
        // A transaction is handed over after its parents.
        let mut alive = vec![false; self.handed.len()];
        for (at, handed) in self.handed.iter().enumerate() {
            let parents_alive = handed.tx.input.iter().all(|input| {
                match self.by_txid.get(&input.previous_output.txid) {
                    Some(parent) => confirmed[*parent] || alive[*parent],
                    None => true,
                }
            });
            alive[at] = handed.in_network
                && !confirmed[at]
                && parents_alive
                && inputs(&handed.tx).is_disjoint(&spent_for_good);
            if alive[at] {
                held.push(at);
            }
        }
        held
    }

    /// The most a node can ask `new` to pay for what it takes out of the mempool, over
    /// every mempool a node can have, and the transactions `new` shares a coin with.
    ///
    /// A mempool is a set of the transactions that may be held in which no two spend the
    /// same coin and every transaction has its unconfirmed parents. `new` gets in only
    /// when its own parents are there. It takes out what shares a coin with it, and what
    /// spends from those.
    fn asked_of(&self, chain: &FakeChain, new: &Transaction) -> (u64, Vec<usize>) {
        let new_txid = new.compute_txid();
        let held: Vec<usize> = self
            .may_be_held(chain)
            .into_iter()
            .filter(|at| self.handed[*at].tx.compute_txid() != new_txid)
            .collect();
        assert!(held.len() <= MOST_SEARCHED);
        let place: HashMap<usize, usize> =
            held.iter().enumerate().map(|(i, at)| (*at, i)).collect();
        let new_inputs = inputs(new);
        let mut conflicts = vec![0u32; held.len()];
        let mut parents = vec![0u32; held.len()];
        let mut direct = 0u32;
        let mut needed = 0u32;
        for (i, at) in held.iter().enumerate() {
            let tx = &self.handed[*at].tx;
            let spent = inputs(tx);
            if !spent.is_disjoint(&new_inputs) {
                direct |= 1 << i;
            }
            for (j, other) in held.iter().enumerate() {
                if i != j && !spent.is_disjoint(&inputs(&self.handed[*other].tx)) {
                    conflicts[i] |= 1 << j;
                }
            }
            for input in &tx.input {
                if let Some(parent) = self
                    .by_txid
                    .get(&input.previous_output.txid)
                    .and_then(|parent| place.get(parent))
                {
                    parents[i] |= 1 << parent;
                }
            }
        }
        for input in &new.input {
            if let Some(parent) = self
                .by_txid
                .get(&input.previous_output.txid)
                .and_then(|parent| place.get(parent))
            {
                needed |= 1 << parent;
            }
        }
        let mut most = 0;
        'mempools: for mempool in 0u32..1 << held.len() {
            if mempool & needed != needed || mempool & direct == 0 {
                continue;
            }
            for i in 0..held.len() {
                if mempool & 1 << i != 0
                    && (mempool & conflicts[i] != 0 || mempool & parents[i] != parents[i])
                {
                    continue 'mempools;
                }
            }
            let mut out = mempool & direct;
            loop {
                let mut more = out;
                for i in 0..held.len() {
                    if mempool & 1 << i != 0 && parents[i] & out != 0 {
                        more |= 1 << i;
                    }
                }
                if more == out {
                    break;
                }
                out = more;
            }
            let fees: u64 = (0..held.len())
                .filter(|i| out & 1 << i != 0)
                .map(|i| self.handed[held[i]].fee)
                .sum();
            most = most.max(fees);
        }
        let shared = held
            .iter()
            .enumerate()
            .filter(|(i, _)| direct & 1 << i != 0)
            .map(|(_, at)| *at)
            .collect();
        (most, shared)
    }

    /// Checks a transaction the wallet built at `asked` sat per 1000 weight units and
    /// handed to the server, and records it.
    fn check(
        &mut self,
        chain: &FakeChain,
        new: &Transaction,
        asked: u64,
        kind: Kind,
        refused: bool,
        seen: &mut Seen,
        at: &str,
    ) {
        let txid = new.compute_txid();
        if self.by_txid.contains_key(&txid) {
            // The same transaction again is no new fee.
            return;
        }
        let fee = fee_of(chain, new);
        let weight = new.weight().to_wu();
        let vsize = new.vsize() as u64;
        seen.built += 1;

        // It pays the rate asked for.
        assert!(
            fee * 1000 >= asked * weight,
            "{at}: {fee} sats for {weight} units is below {asked}"
        );
        // And not more. The fee is set before signing, for signatures of the largest
        // size, and rounded up.
        let for_signatures = 16 * new.input.len() as u64 + 16;
        let at_rate = |weight: u64| (asked * weight).div_ceil(1000);
        let most = match kind {
            Kind::Child => u64::MAX,
            Kind::Everything => at_rate(weight + for_signatures) + 2,
            Kind::Payment if new.output.len() > 1 => at_rate(weight + for_signatures) + 2,
            // No change output: the change was below the dust limit of the largest kind
            // of output, 546 sats, after the fee of the largest, 172 units.
            Kind::Payment => at_rate(weight + for_signatures + 172) + 2 + 546,
        };
        assert!(
            fee <= most,
            "{at}: {fee} sats for {weight} units at {asked} is above {most} ({kind:?})"
        );

        // A node that holds what it shares a coin with takes it: it pays for all it
        // takes out and for its own relay, at a rate above each one it shares a coin with.
        let (asked_for, shared) = self.asked_of(chain, new);
        if !shared.is_empty() {
            seen.replacements += 1;
            if shared.len() > 1 {
                seen.over_several += 1;
            }
            assert!(
                fee >= asked_for + vsize,
                "{at}: {fee} sats where a node asks {asked_for} and {vsize} for relay"
            );
            for rival in shared {
                let rival = &self.handed[rival];
                assert!(
                    u128::from(fee) * u128::from(rival.tx.weight().to_wu())
                        > u128::from(rival.fee) * u128::from(weight),
                    "{at}: the rate is not above the rate of {}",
                    rival.tx.compute_txid()
                );
            }
        }
        self.by_txid.insert(txid, self.handed.len());
        self.kinds.insert(txid, kind);
        self.handed.push(Handed {
            tx: new.clone(),
            fee,
            in_network: !refused,
        });
    }
}

fn kwu(sat_per_kwu: u64) -> OnchainFeeRate {
    OnchainFeeRate { sat_per_kwu }
}

fn refused(result: &OnchainSendResult) -> bool {
    matches!(result, OnchainSendResult::Rejected { .. })
}

/// One call an app makes, at one rate.
#[derive(Clone)]
enum Call {
    Pay { to: String, amount: u64 },
    Everything { to: String },
    Bump { txid: String },
    Child { txid: String },
}

async fn make(
    wallet: &Arc<OnchainWallet>,
    call: &Call,
    rate: u64,
    prepared: bool,
) -> Result<OnchainSendResult, OnchainWalletError> {
    let wallet = wallet.clone();
    let rate = kwu(rate);
    match (call.clone(), prepared) {
        (Call::Pay { to, amount }, false) => wallet.send_to_address(to, amount, rate, None).await,
        (Call::Pay { to, amount }, true) => {
            // The quote, the prepared transaction and the send say the same.
            let quote = wallet
                .clone()
                .calculate_total_fee(to.clone(), amount, rate, None)
                .await;
            match wallet.prepare_send_to_address(to, amount, rate, None).await {
                Ok(prepared) => {
                    assert_eq!(quote, Ok(prepared.mining_fee_sats()));
                    prepared.broadcast().await
                }
                Err(error) => {
                    if let (Err(quoted), OnchainWalletError::ReplacementFeeTooLow { .. }) =
                        (&quote, &error)
                    {
                        assert_eq!(quoted, &error);
                    }
                    Err(error)
                }
            }
        }
        (Call::Everything { to }, false) => wallet.send_all_to_address(to, rate, None).await,
        (Call::Everything { to }, true) => {
            let quote = wallet.clone().quote_send_all(to.clone(), rate, None).await;
            match wallet.prepare_send_all_to_address(to, rate, None).await {
                Ok(prepared) => {
                    assert_eq!(
                        quote.map(|quote| quote.fee_sats),
                        Ok(prepared.mining_fee_sats())
                    );
                    prepared.broadcast().await
                }
                Err(error) => {
                    assert_eq!(quote.err(), Some(error.clone()));
                    Err(error)
                }
            }
        }
        (Call::Bump { txid }, false) => wallet.bump_fee_by_rbf(txid, rate).await,
        (Call::Bump { txid }, true) => {
            wallet
                .prepare_bump_fee_by_rbf(txid, rate)
                .await?
                .broadcast()
                .await
        }
        (Call::Child { txid }, false) => wallet.accelerate_by_cpfp(txid, Some(rate), None).await,
        (Call::Child { txid }, true) => {
            wallet
                .prepare_accelerate_by_cpfp(txid, Some(rate), None)
                .await?
                .broadcast()
                .await
        }
    }
}

const RATES: [u64; 8] = [250, 253, 500, 1_250, 2_500, 7_500, 20_000, 60_000];

async fn history(seed: u64, steps: usize, seen: &mut Seen) {
    let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    // Every second wallet holds coins of all four address types.
    let wallet = if seed % 2 == 0 {
        let coins: Vec<u64> = (0..dice.between(3, 8))
            .map(|_| dice.between(30_000, 2_000_000))
            .collect();
        funded(dir.path(), &chain, &coins).await
    } else {
        let wallet = open_mixed(dir.path(), &chain);
        for _ in 0..dice.between(3, 8) {
            let address_type = [
                OnchainAddressType::NativeSegwit,
                OnchainAddressType::Taproot,
                OnchainAddressType::NestedSegwit,
                OnchainAddressType::Legacy,
            ][dice.below(4)];
            fund_type(
                &wallet,
                &chain,
                address_type,
                dice.between(30_000, 2_000_000),
            )
            .await;
        }
        wallet.clone().sync().await.unwrap();
        wallet
    };
    wallet.set_eviction_grace_for_test(0);
    let recipients = [address_of(0x51), address_of(0x52), address_of(0x53)];
    let mut model = Model::default();

    for step in 0..steps {
        let at = format!("seed {seed} step {step}");
        let rows = pending(&wallet).await;
        let any_row =
            |dice: &mut Dice| (!rows.is_empty()).then(|| rows[dice.below(rows.len())].txid.clone());
        let call = match dice.below(100) {
            0..=34 => Some(Call::Pay {
                to: recipients[dice.below(3)].clone(),
                amount: dice.between(5_000, 400_000),
            }),
            35..=37 => Some(Call::Everything {
                to: recipients[dice.below(3)].clone(),
            }),
            38..=57 => any_row(&mut dice).map(|txid| Call::Bump { txid }),
            58..=62 => any_row(&mut dice).map(|txid| Call::Child { txid }),
            63..=79 => {
                // The server loses a transaction, and the wallet finds out.
                let live: Vec<Txid> = model
                    .handed
                    .iter()
                    .map(|handed| handed.tx.compute_txid())
                    .filter(|txid| chain.has_tx(*txid) && !chain.is_confirmed(*txid))
                    .collect();
                if !live.is_empty() {
                    chain.drop_tx(live[dice.below(live.len())]);
                }
                wallet.clone().sync().await.unwrap();
                None
            }
            80..=84 => {
                wallet.clone().sync().await.unwrap();
                None
            }
            85..=90 => {
                // A miner that kept a transaction confirms it, with its parents.
                let held = model.may_be_held(&chain);
                if !held.is_empty() {
                    let known: Vec<Transaction> = model
                        .handed
                        .iter()
                        .map(|handed| handed.tx.clone())
                        .collect();
                    let tx = &model.handed[held[dice.below(held.len())]].tx;
                    chain.mine_tx(tx, &known);
                }
                wallet.clone().sync().await.unwrap();
                None
            }
            91..=95 => {
                // A node that kept a transaction relays it back.
                let held = model.may_be_held(&chain);
                if !held.is_empty() {
                    chain.relay(&model.handed[held[dice.below(held.len())]].tx);
                }
                wallet.clone().sync().await.unwrap();
                None
            }
            _ => {
                for row in &rows {
                    if row.state == OnchainBroadcastState::Dropped && dice.below(2) == 0 {
                        wallet
                            .clone()
                            .dismiss_dropped_broadcast(row.txid.clone())
                            .await
                            .unwrap();
                    }
                }
                None
            }
        };
        let Some(call) = call else { continue };
        let kind = match &call {
            Call::Pay { .. } => Kind::Payment,
            Call::Everything { .. } => Kind::Everything,
            Call::Child { .. } => Kind::Child,
            Call::Bump { txid } => model
                .kinds
                .get(&txid.parse::<Txid>().unwrap())
                .copied()
                .unwrap_or(Kind::Payment),
        };
        let prepared = dice.below(3) == 0;
        let mut rate = RATES[dice.below(RATES.len())] + dice.between(0, 300);
        let mut again = false;
        loop {
            let before = chain.broadcast_count();
            let result = make(&wallet, &call, rate, prepared).await;
            let handed: Vec<Transaction> = chain.broadcasts.lock().unwrap()[before..].to_vec();
            match result {
                Ok(result) => {
                    assert!(!handed.is_empty(), "{at}");
                    for tx in &handed {
                        model.check(&chain, tx, rate, kind, refused(&result), seen, &at);
                    }
                    break;
                }
                Err(OnchainWalletError::ReplacementFeeTooLow { min_sat_per_kwu }) => {
                    // Nothing went out, the rate named is above the one asked for, and
                    // at that rate the call is not sent away for its fee again.
                    assert!(handed.is_empty(), "{at}");
                    assert!(min_sat_per_kwu > rate, "{at}");
                    assert!(min_sat_per_kwu <= 1_250_000, "{at}");
                    assert!(
                        !again,
                        "{at}: asked again at {rate}, named {min_sat_per_kwu}"
                    );
                    again = true;
                    seen.asked_again += 1;
                    rate = min_sat_per_kwu;
                }
                Err(_) => {
                    assert!(handed.is_empty(), "{at}");
                    break;
                }
            }
        }
        if model.may_be_held(&chain).len() >= MOST_SEARCHED {
            break;
        }
    }
}

async fn histories(seeds: std::ops::Range<u64>) {
    let mut seen = Seen::default();
    for seed in seeds {
        history(seed, 60, &mut seen).await;
    }
    // The histories reach what they are for.
    assert!(seen.built >= 150, "{seen:?}");
    assert!(seen.replacements >= 40, "{seen:?}");
    assert!(seen.asked_again >= 15, "{seen:?}");
    assert!(seen.over_several >= 5, "{seen:?}");
}

#[tokio::test]
async fn no_call_pays_more_than_its_rate_or_less_than_a_node_asks_part_1() {
    histories(0..12).await;
}

#[tokio::test]
async fn no_call_pays_more_than_its_rate_or_less_than_a_node_asks_part_2() {
    histories(12..24).await;
}

#[tokio::test]
async fn no_call_pays_more_than_its_rate_or_less_than_a_node_asks_part_3() {
    histories(24..36).await;
}

#[tokio::test]
async fn no_call_pays_more_than_its_rate_or_less_than_a_node_asks_part_4() {
    histories(36..48).await;
}

/// More histories, for a run by hand: `FEE_RULE_SEEDS=1000..1400`, with `--ignored`.
#[tokio::test]
#[ignore = "long"]
async fn no_call_pays_more_than_its_rate_or_less_than_a_node_asks_long() {
    let range = std::env::var("FEE_RULE_SEEDS").unwrap_or_else(|_| "1000..1100".into());
    let (from, to) = range.split_once("..").unwrap();
    let mut seen = Seen::default();
    for seed in from.parse::<u64>().unwrap()..to.parse().unwrap() {
        history(seed, 60, &mut seen).await;
    }
    // `FEE_RULE_SHOW=1` fails the run with what the histories reached.
    assert!(std::env::var("FEE_RULE_SHOW").is_err(), "{seen:?}");
}
