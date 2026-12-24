//! The fee rule, on random wallets and histories.
//!
//! The wallet never pays more than the rate it is asked for, and never hands out a
//! replacement a node would refuse for its fee. When a replacement needs more than the
//! rate asked for, the call fails with `ReplacementFeeTooLow` and a rate at which it
//! makes the transaction. That rate is not always the lowest one: the transaction made
//! at it pays what a node asks or more, and never more than [`MOST_ABOVE`] times that.
//!
//! Nothing here uses the code that builds a transaction or works out what a replacement
//! costs. Fees are counted from the transactions the wallet handed to the server, and
//! what a node asks of a replacement is found by trying every mempool a node can have.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bitcoin::{OutPoint, ScriptBuf, Transaction, Txid};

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
    /// Calls that named coins.
    named: usize,
    /// Rates named that were checked from above.
    bounded: usize,
    /// Rates named that were not the lowest, or fees above [`MOST_ABOVE`] times what a
    /// node asks.
    not_lowest: Vec<String>,
    /// Fees at a rate named that were above what a node asks, and the most one was
    /// above it, in thousandths.
    above: usize,
    most_above: u64,
    /// Rates named with a lower rate on the way up to them that the call is made at,
    /// and the most one was above that rate, in thousandths.
    lower: usize,
    most_lower: u64,
}

/// The size a node counts, and `fee` over it in sat per 1000 virtual bytes, rounded
/// down, which is the number a node compares.
fn vsize_of(weight: u64) -> u64 {
    weight.div_ceil(4)
}

fn node_rate(fee: u64, vsize: u64) -> u64 {
    fee * 1000 / vsize.max(1)
}

/// What a node asks of a replacement.
struct Asked {
    /// The most the transactions it takes out of a mempool pay together.
    fees: u64,
    /// The highest rate one that shares a coin with it reaches, alone or with a set of
    /// the transactions spending from it that a mempool holds with it.
    rate: u64,
    /// The transactions it shares a coin with.
    shared: Vec<usize>,
    /// In some mempool it spends an unconfirmed coin that came from no transaction the
    /// ones it shares a coin with there spent from: a node refuses that. Not counted
    /// when each of those shares a coin the wallet had to spend.
    adds_unconfirmed: bool,
}

/// The wallet works out what a node asks as that or more, and names the first rate a
/// refusal leads to at which the call is made. At a rate it named, a fee is at most this
/// many times what a node asks, and the rate at most this many times a lower one that
/// works.
const MOST_ABOVE: u64 = 2;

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
    fn asked_of(&self, chain: &FakeChain, new: &Transaction, forced: &HashSet<OutPoint>) -> Asked {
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
        let mut rate = 0;
        let mut adds_unconfirmed = false;
        let unconfirmed: Vec<Txid> = new
            .input
            .iter()
            .map(|input| input.previous_output.txid)
            .filter(|parent| {
                self.by_txid
                    .get(parent)
                    .is_some_and(|parent| place.contains_key(parent))
            })
            .collect();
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
            let spent_from: HashSet<Txid> = (0..held.len())
                .filter(|i| mempool & direct & 1 << i != 0)
                .flat_map(|i| &self.handed[held[i]].tx.input)
                .map(|input| input.previous_output.txid)
                .collect();
            let all_on_forced = (0..held.len())
                .filter(|i| mempool & direct & 1 << i != 0)
                .all(|i| !inputs(&self.handed[held[i]].tx).is_disjoint(forced));
            adds_unconfirmed |= !all_on_forced
                && unconfirmed
                    .iter()
                    .any(|parent| !spent_from.contains(parent));
            let mut out = mempool & direct;
            loop {
                let mut more = out;
                for (i, spends) in parents.iter().enumerate() {
                    if mempool & 1 << i != 0 && spends & out != 0 {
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
            // The rate of each one it shares a coin with: a node before cluster mempool
            // compares with that one alone, a node with it compares with the chunk that
            // one is mined in, which is that one with transactions that spend from it.
            for i in (0..held.len()).filter(|i| mempool & direct & 1 << i != 0) {
                let mut below = 0u32;
                loop {
                    let mut more = below;
                    for (j, spends) in parents.iter().enumerate() {
                        if j != i && mempool & 1 << j != 0 && spends & (below | 1 << i) != 0 {
                            more |= 1 << j;
                        }
                    }
                    if more == below {
                        break;
                    }
                    below = more;
                }
                let mut subset = below;
                loop {
                    let members: Vec<usize> =
                        (0..held.len()).filter(|j| subset & 1 << j != 0).collect();
                    if members.iter().all(|j| parents[*j] & below & !subset == 0) {
                        let fee: u64 = members.iter().map(|j| self.handed[held[*j]].fee).sum();
                        let vsize: u64 = members
                            .iter()
                            .map(|j| vsize_of(self.handed[held[*j]].tx.weight().to_wu()))
                            .sum();
                        let own = &self.handed[held[i]];
                        rate = rate.max(node_rate(
                            own.fee + fee,
                            vsize_of(own.tx.weight().to_wu()) + vsize,
                        ));
                    }
                    if subset == 0 {
                        break;
                    }
                    subset = (subset - 1) & below;
                }
            }
        }
        let shared = held
            .iter()
            .enumerate()
            .filter(|(i, _)| direct & 1 << i != 0)
            .map(|(_, at)| *at)
            .collect();
        Asked {
            fees: most,
            rate,
            shared,
            adds_unconfirmed,
        }
    }

    /// The coins of `new`, and what a node may hold: fee, weight and coins of each, with
    /// a star on those of `shared`.
    fn shown(
        &self,
        chain: &FakeChain,
        new: &Transaction,
        shared: &[usize],
    ) -> (String, Vec<String>) {
        let short =
            |outpoint: &OutPoint| format!("{}:{}", &outpoint.txid.to_string()[..6], outpoint.vout);
        let held: Vec<String> = self
            .may_be_held(chain)
            .into_iter()
            .map(|at| {
                let handed = &self.handed[at];
                let mut coins: Vec<String> = inputs(&handed.tx).iter().map(short).collect();
                coins.sort();
                format!(
                    "{}{} {} sats {} wu [{}]",
                    if shared.contains(&at) { "*" } else { "" },
                    &handed.tx.compute_txid().to_string()[..6],
                    handed.fee,
                    handed.tx.weight().to_wu(),
                    coins.join(" ")
                )
            })
            .collect();
        let mut coins: Vec<String> = inputs(new).iter().map(short).collect();
        coins.sort();
        (coins.join(" "), held)
    }

    /// Checks a transaction the wallet built at `asked` sat per 1000 weight units and
    /// handed to the server, and records it. `named` when the wallet named that rate: the
    /// fee is then at most [`MOST_ABOVE`] times what a node asks. `chose` with the script
    /// paid when the wallet chose the coins of a payment: then it adds no unconfirmed
    /// coin a node would refuse, beside the coins it had to spend, those of earlier
    /// transactions that paid the same script.
    #[allow(clippy::too_many_arguments)]
    fn check(
        &mut self,
        chain: &FakeChain,
        new: &Transaction,
        asked: u64,
        kind: Kind,
        refused: bool,
        named: bool,
        chose: Option<&ScriptBuf>,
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
        let forced: HashSet<OutPoint> = chose
            .into_iter()
            .flat_map(|script| {
                self.handed
                    .iter()
                    .filter(move |handed| {
                        handed
                            .tx
                            .output
                            .iter()
                            .any(|output| &output.script_pubkey == script)
                    })
                    .flat_map(|handed| inputs(&handed.tx))
            })
            .collect();
        let node = self.asked_of(chain, new, &forced);
        if !node.shared.is_empty() {
            seen.replacements += 1;
            if node.shared.len() > 1 {
                seen.over_several += 1;
            }
            assert!(
                fee >= node.fees + vsize,
                "{at}: {fee} sats where a node asks {} and {vsize} for relay",
                node.fees
            );
            // A node asks for a rate above each one's. The wallet promises 1 sat/vB more.
            assert!(
                node_rate(fee, vsize) >= node.rate + 1000,
                "{at}: {fee} sats for {vsize} vbytes is not 1 sat/vB above {} per 1000",
                node.rate
            );
            assert!(
                chose.is_none() || !node.adds_unconfirmed,
                "{at}: a replacement with an unconfirmed coin that what it replaces did not spend from: {:#?}",
                self.shown(chain, new, &node.shared)
            );
        }
        // At the rate named the fee is at most [`MOST_ABOVE`] times what a node asks:
        // 1 sat/vB above the rate to beat, and what the size before signing and the
        // rounding of the rate add. A child pays for its parents on top, by design.
        if named && kind != Kind::Child {
            seen.bounded += 1;
            let planned = vsize_of(weight + for_signatures);
            let by_rate = ((node.rate + 1000) * planned).div_ceil(1000);
            let most = (node.fees + planned).max(by_rate)
                + (weight + for_signatures).div_ceil(1000)
                + 2
                + if kind == Kind::Payment && new.output.len() == 1 {
                    546 + at_rate(172)
                } else {
                    0
                };
            if fee > most {
                seen.above += 1;
                seen.most_above = seen.most_above.max(fee * 1000 / most.max(1));
            }
            if fee > most * MOST_ABOVE {
                let (coins, held) = self.shown(chain, new, &node.shared);
                seen.not_lowest.push(format!(
                    "{at}: at the rate named, {asked}, pays {fee} for {weight} wu where a node asks {most} ({kind:?}, [{coins}]); held {held:#?}"
                ));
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
    Pay {
        to: String,
        amount: u64,
        named: Option<Vec<OnchainOutPoint>>,
    },
    Everything {
        to: String,
        named: Option<Vec<OnchainOutPoint>>,
    },
    Bump {
        txid: String,
    },
    Child {
        txid: String,
    },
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
        (Call::Pay { to, amount, named }, false) => {
            let quote = wallet
                .clone()
                .calculate_total_fee(to.clone(), amount, rate, named.clone())
                .await;
            let sent = wallet
                .send_to_address(to, amount, rate, named.clone())
                .await;
            // Every failure of the send is the failure of the quote, but for an amount
            // the balance covers only without its fee, which is quoted as a send of
            // everything.
            match (&quote, &sent) {
                (Ok(_), Ok(_)) => {}
                (Err(quoted), Err(error)) if quoted == error => {}
                (Ok(_), Err(OnchainWalletError::InsufficientFunds)) if named.is_none() => {}
                other => panic!("the quote and the send disagree: {other:?}"),
            }
            sent
        }
        (Call::Pay { to, amount, named }, true) => {
            // The quote, the prepared transaction and the send say the same.
            let quote = wallet
                .clone()
                .calculate_total_fee(to.clone(), amount, rate, named.clone())
                .await;
            match wallet
                .prepare_send_to_address(to, amount, rate, named)
                .await
            {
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
        (Call::Everything { to, named }, false) => {
            wallet.send_all_to_address(to, rate, named).await
        }
        (Call::Everything { to, named }, true) => {
            let quote = wallet
                .clone()
                .quote_send_all(to.clone(), rate, named.clone())
                .await;
            match wallet.prepare_send_all_to_address(to, rate, named).await {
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

/// Whether the wallet would make `call` at `rate`, without making it.
async fn quote(
    wallet: &Arc<OnchainWallet>,
    call: &Call,
    rate: u64,
) -> Result<(), OnchainWalletError> {
    let wallet = wallet.clone();
    let prepared = match call.clone() {
        Call::Pay { to, amount, named } => {
            return wallet
                .calculate_total_fee(to, amount, kwu(rate), named)
                .await
                .map(|_| ())
        }
        Call::Everything { to, named } => {
            return wallet
                .quote_send_all(to, kwu(rate), named)
                .await
                .map(|_| ())
        }
        Call::Bump { txid } => wallet.prepare_bump_fee_by_rbf(txid, kwu(rate)).await?,
        Call::Child { txid } => {
            wallet
                .prepare_accelerate_by_cpfp(txid, Some(kwu(rate)), None)
                .await?
        }
    };
    prepared.cancel().await
}

fn describe(call: &Call) -> String {
    let count = |named: &Option<Vec<OnchainOutPoint>>| named.as_ref().map_or(0, Vec::len);
    match call {
        Call::Pay { amount, named, .. } => format!("pays {amount} from {} named", count(named)),
        Call::Everything { named, .. } => format!("sends everything of {} named", count(named)),
        Call::Bump { .. } => "bumps".into(),
        Call::Child { .. } => "child".into(),
    }
}

const RATES: [u64; 8] = [250, 253, 500, 1_250, 2_500, 7_500, 20_000, 60_000];

/// Every second coin is a small one, which a rate makes worth less than its own input.
fn coin_size(dice: &mut Dice, least: u64) -> u64 {
    if dice.below(2) == 0 {
        dice.between(least, 9_000)
    } else {
        dice.between(30_000, 2_000_000)
    }
}

async fn history(seed: u64, steps: usize, seen: &mut Seen) {
    let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    // Every second wallet holds coins of all four address types.
    let wallet = if seed % 2 == 0 {
        let coins: Vec<u64> = (0..dice.between(3, 12))
            .map(|_| coin_size(&mut dice, 400))
            .collect();
        funded(dir.path(), &chain, &coins).await
    } else {
        let wallet = open_mixed(dir.path(), &chain);
        for _ in 0..dice.between(3, 12) {
            let address_type = [
                OnchainAddressType::NativeSegwit,
                OnchainAddressType::Taproot,
                OnchainAddressType::NestedSegwit,
                OnchainAddressType::Legacy,
            ][dice.below(4)];
            let sats = coin_size(&mut dice, 700);
            fund_type(&wallet, &chain, address_type, sats).await;
        }
        wallet.clone().sync().await.unwrap();
        wallet
    };
    wallet.set_eviction_grace_for_test(0);
    // The same transactions each time the history runs.
    wallet.set_change_place_for_test(seed);
    let recipients = [address_of(0x51), address_of(0x52), address_of(0x53)];
    let mut model = Model::default();

    for step in 0..steps {
        let at = format!("seed {seed} step {step}");
        // In one order, so a seed runs the same history each time.
        let mut rows = pending(&wallet).await;
        rows.sort_by(|a, b| a.txid.cmp(&b.txid));
        let any_row =
            |dice: &mut Dice| (!rows.is_empty()).then(|| rows[dice.below(rows.len())].txid.clone());
        // One call in four names the coins it spends.
        let mut coins_now = spendable(&wallet).await;
        coins_now.sort_by(|a, b| (&a.txid, a.vout).cmp(&(&b.txid, b.vout)));
        let pick = |dice: &mut Dice| -> Option<Vec<OnchainOutPoint>> {
            if dice.below(4) != 0 || coins_now.is_empty() {
                return None;
            }
            let mut picked: Vec<OnchainOutPoint> = coins_now
                .iter()
                .filter(|_| dice.below(3) == 0)
                .map(outpoint)
                .collect();
            if picked.is_empty() {
                picked.push(outpoint(&coins_now[dice.below(coins_now.len())]));
            }
            Some(picked)
        };
        let call = match dice.below(100) {
            0..=34 => Some(Call::Pay {
                to: recipients[dice.below(3)].clone(),
                amount: if dice.below(3) == 0 {
                    dice.between(600, 6_000)
                } else {
                    dice.between(5_000, 400_000)
                },
                named: pick(&mut dice),
            }),
            35..=39 => Some(Call::Everything {
                to: recipients[dice.below(3)].clone(),
                named: pick(&mut dice),
            }),
            40..=57 => any_row(&mut dice).map(|txid| Call::Bump { txid }),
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
            // A bump of a send of everything can add coins and leave change too small.
            Call::Bump { txid } => match model.kinds.get(&txid.parse::<Txid>().unwrap()) {
                Some(Kind::Child) => Kind::Child,
                _ => Kind::Payment,
            },
        };
        if matches!(
            &call,
            Call::Pay { named: Some(_), .. } | Call::Everything { named: Some(_), .. }
        ) {
            seen.named += 1;
        }
        let at = format!("{at} {}", describe(&call));
        let chose = match &call {
            Call::Pay {
                to, named: None, ..
            } => Some(
                to.parse::<bitcoin::Address<bitcoin::address::NetworkUnchecked>>()
                    .unwrap()
                    .assume_checked()
                    .script_pubkey(),
            ),
            _ => None,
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
                        model.check(
                            &chain,
                            tx,
                            rate,
                            kind,
                            refused(&result),
                            again,
                            chose.as_ref(),
                            seen,
                            &at,
                        );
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
                    // The rate named is not far above the lowest: the lowest rate on the
                    // way up to it that the call is made at is counted, and has to be
                    // within [`MOST_ABOVE`] times.
                    let mut tried = rate + 1;
                    let mut ladder = Vec::new();
                    while tried < min_sat_per_kwu - 1 {
                        ladder.push(tried);
                        tried += tried / 8 + 1;
                    }
                    if min_sat_per_kwu > rate + 1 {
                        ladder.push(min_sat_per_kwu - 1);
                    }
                    for tried in ladder {
                        if quote(&wallet, &call, tried).await.is_ok() {
                            seen.lower += 1;
                            seen.most_lower = seen.most_lower.max(min_sat_per_kwu * 1000 / tried);
                            if min_sat_per_kwu > tried * MOST_ABOVE {
                                seen.not_lowest.push(format!(
                                    "{at}: at {rate} named {min_sat_per_kwu}, made at {tried}"
                                ));
                            }
                            break;
                        }
                    }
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
    assert!(seen.named >= 20, "{seen:?}");
    assert!(seen.bounded >= 15, "{seen:?}");
    assert!(seen.not_lowest.is_empty(), "{:#?}", seen.not_lowest);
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

/// Histories that found something once. 1059: a layout of one address type that could
/// not pay its rival displaced the one that could. 1069: a fee bump added the largest
/// coin under a lost transaction where a small one under a cheaper one did, and named
/// six times the rate. 1100: a payment takes an unconfirmed
/// coin beside a lost transaction that did not spend from the same parent, when nothing
/// keeps it from that.
#[tokio::test]
async fn the_histories_that_found_something_hold() {
    let mut seen = Seen::default();
    for seed in [1059, 1069, 1100] {
        history(seed, 60, &mut seen).await;
    }
    assert!(seen.not_lowest.is_empty(), "{:#?}", seen.not_lowest);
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
    assert!(seen.not_lowest.is_empty(), "{:#?}", seen.not_lowest);
    // `FEE_RULE_SHOW=1` fails the run with what the histories reached.
    assert!(std::env::var("FEE_RULE_SHOW").is_err(), "{seen:?}");
}
