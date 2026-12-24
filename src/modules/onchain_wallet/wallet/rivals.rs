//! What a new transaction has to pay because of transactions this wallet handed out
//! earlier that spend the same coins. Nothing here reads the wallets.
//!
//! A node that kept one of those takes a transaction spending one of its coins only as a
//! replacement: at a higher rate than each transaction it pushes out, and with a fee of at
//! least theirs together plus 1 sat/vB for its own relay (BIP 125 rules 3 and 4). The
//! wallet does not know which of them a node holds, so it asks for the most any node
//! could ask.
//!
//! Rates are compared as a node compares them: the fee over the size in virtual bytes,
//! which is a quarter of the weight rounded up, in sat per 1000 of them rounded down.

use std::collections::{BTreeMap, HashMap, HashSet};

use bitcoin::{OutPoint, Transaction, Txid};

/// A stored transaction that a node may still hold.
struct Rival {
    txid: Txid,
    fee: u64,
    vsize: u64,
    inputs: Vec<OutPoint>,
}

/// The transactions this wallet handed out that are not in a block, by the coins they
/// spend.
pub(super) struct Rivals {
    rows: Vec<Rival>,
    by_coin: HashMap<OutPoint, Vec<usize>>,
    /// By the transaction whose output they spend.
    children: HashMap<Txid, Vec<usize>>,
}

/// What the rivals on a transaction's coins ask of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Floor {
    /// No node holds rivals on these coins that pay more than this together, with the
    /// transactions that spend from them.
    pub fee: u64,
    /// The highest rate one of them reaches, alone or together with transactions that
    /// spend from it, in sat per 1000 virtual bytes.
    pub top_sat_per_kvb: u64,
}

/// `fee` over `weight` in sat/kwu, rounded down.
pub(super) fn rate_of(fee: u64, weight: u64) -> u64 {
    if weight == 0 {
        return 0;
    }
    u64::try_from(u128::from(fee) * 1000 / u128::from(weight)).unwrap_or(u64::MAX)
}

/// The size a node counts for `weight`, in virtual bytes.
fn vsize_of(weight: u64) -> u64 {
    weight.div_ceil(4)
}

/// `fee` over `vsize` in sat per 1000 virtual bytes, rounded down, as a node has it.
fn node_rate(fee: u64, vsize: u64) -> u64 {
    if vsize == 0 {
        return 0;
    }
    u64::try_from(u128::from(fee) * 1000 / u128::from(vsize)).unwrap_or(u64::MAX)
}

impl Rivals {
    /// Groups larger than this are not searched for a transaction that conflicts with
    /// all the others. The answer is then higher than needed, never lower.
    const MAX_PEELED: usize = 64;

    /// With more transactions than this spending from a rival, the rate they reach
    /// together is not searched. The answer is then higher than needed, never lower.
    const MAX_SEARCHED: usize = 10;

    /// From each transaction and its fee. One given twice counts once.
    pub(super) fn new<'a>(transactions: impl Iterator<Item = (&'a Transaction, u64)>) -> Self {
        let mut seen: HashSet<Txid> = HashSet::new();
        let mut rows = Vec::new();
        for (tx, fee) in transactions {
            let txid = tx.compute_txid();
            if !seen.insert(txid) {
                continue;
            }
            rows.push(Rival {
                txid,
                fee,
                vsize: vsize_of(tx.weight().to_wu()),
                inputs: tx.input.iter().map(|input| input.previous_output).collect(),
            });
        }
        // In one order, whatever order they came in.
        rows.sort_by_key(|rival| rival.txid);
        let mut by_coin: HashMap<OutPoint, Vec<usize>> = HashMap::new();
        let mut children: HashMap<Txid, Vec<usize>> = HashMap::new();
        for (index, rival) in rows.iter().enumerate() {
            for outpoint in &rival.inputs {
                by_coin.entry(*outpoint).or_default().push(index);
                let spenders = children.entry(outpoint.txid).or_default();
                if spenders.last() != Some(&index) {
                    spenders.push(index);
                }
            }
        }
        Self {
            rows,
            by_coin,
            children,
        }
    }

    /// Whether a rival spends `outpoint`.
    pub(super) fn spends(&self, outpoint: &OutPoint) -> bool {
        self.by_coin.contains_key(outpoint)
    }

    /// The rivals that spend one of `inputs`.
    fn direct(&self, inputs: impl Iterator<Item = OutPoint>) -> Vec<usize> {
        let mut found: Vec<usize> = inputs
            .filter_map(|outpoint| self.by_coin.get(&outpoint))
            .flatten()
            .copied()
            .collect();
        found.sort_unstable();
        found.dedup();
        found
    }

    /// What a transaction spending `inputs` has to beat, or `None` without a rival there.
    ///
    /// Two rivals that share a coin are never in one mempool, so the fee is not the sum
    /// of them all. The rivals are split into groups that share no coin, and the groups
    /// add up. In a group, a rival that shares a coin with every other one is in a
    /// mempool alone, so the group is worth that rival or the rest, whichever is more.
    /// What is left is covered by sets of rivals on one coin, the largest first, and each
    /// set counts its best paid. That is exact for a payment and its fee bumps, which all
    /// spend the coins of the first, and for a send over several such payments. For other
    /// shapes it can be more than any node asks, and is never less.
    ///
    /// Each rival counts with the stored transactions that spend from it: a node pushes
    /// those out with it, and asks for their fees too. Of those that share a coin, a
    /// second version of a child say, a node holds one, and the best paid counts.
    ///
    /// The rate to beat is the highest a rival reaches together with any set of those
    /// transactions a mempool can hold with it: no two of the set share a coin, and each
    /// has its parents in it. A node before cluster mempool asks for more than the rate
    /// of each transaction that shares a coin with the new one, a node with it for more
    /// than the rate of the chunk each of them is mined in, and neither is above this.
    /// A child alone is no such set: its rate is its parent's concern only together with
    /// the parent.
    pub(super) fn floor(&self, inputs: impl Iterator<Item = OutPoint>) -> Option<Floor> {
        let direct = self.direct(inputs);
        if direct.is_empty() {
            return None;
        }
        let is_direct: HashSet<usize> = direct.iter().copied().collect();
        let mut top = 0u64;
        let mut paid: HashMap<usize, u64> = HashMap::new();
        let mut worth: Vec<u64> = Vec::with_capacity(direct.len());
        for at in &direct {
            let Some(rival) = self.rows.get(*at) else {
                worth.push(0);
                continue;
            };
            let mut seen: HashSet<usize> = HashSet::new();
            let mut descendants: Vec<&Rival> = Vec::new();
            let mut queue = vec![rival.txid];
            while let Some(txid) = queue.pop() {
                for child in self.children.get(&txid).into_iter().flatten() {
                    // One that spends a coin of the new transaction itself is counted
                    // on its own.
                    if is_direct.contains(child) || !seen.insert(*child) {
                        continue;
                    }
                    if let Some(descendant) = self.rows.get(*child) {
                        descendants.push(descendant);
                        queue.push(descendant.txid);
                    }
                }
            }
            // In one order, whatever order they were found in.
            descendants.sort_by_key(|descendant| descendant.txid);
            let mut by_coin: BTreeMap<OutPoint, Vec<usize>> = BTreeMap::new();
            for (position, descendant) in descendants.iter().enumerate() {
                for outpoint in &descendant.inputs {
                    by_coin.entry(*outpoint).or_default().push(position);
                }
            }
            worth.push(self.worth(*at, &is_direct, &mut paid));
            top = top.max(Self::top_rate(rival, &descendants, &by_coin));
        }
        // From here on a rival is its position in `direct`.
        let mut by_coin: BTreeMap<OutPoint, Vec<usize>> = BTreeMap::new();
        for (position, at) in direct.iter().enumerate() {
            for outpoint in self
                .rows
                .get(*at)
                .into_iter()
                .flat_map(|rival| &rival.inputs)
            {
                by_coin.entry(*outpoint).or_default().push(position);
            }
        }
        let all: Vec<usize> = (0..direct.len()).collect();
        Some(Floor {
            fee: Self::most(&all, &worth, &by_coin),
            top_sat_per_kvb: top,
        })
    }

    /// The most a node gets back for pushing out the rival `at`: its fee, and the most
    /// the stored transactions that spend from it are worth in one mempool. Those that
    /// share a coin are never in one, so they count as rivals on one coin do. `paid`
    /// keeps what was worked out.
    fn worth(&self, at: usize, is_direct: &HashSet<usize>, paid: &mut HashMap<usize, u64>) -> u64 {
        if let Some(known) = paid.get(&at) {
            return *known;
        }
        let Some(rival) = self.rows.get(at) else {
            return 0;
        };
        // One that spends a coin of the new transaction itself is counted on its own.
        let children: Vec<usize> = self
            .children
            .get(&rival.txid)
            .into_iter()
            .flatten()
            .copied()
            .filter(|child| !is_direct.contains(child))
            .collect();
        let fees: Vec<u64> = children
            .iter()
            .map(|child| self.worth(*child, is_direct, paid))
            .collect();
        let mut by_coin: BTreeMap<OutPoint, Vec<usize>> = BTreeMap::new();
        for (position, child) in children.iter().enumerate() {
            for outpoint in self
                .rows
                .get(*child)
                .into_iter()
                .flat_map(|child| &child.inputs)
            {
                by_coin.entry(*outpoint).or_default().push(position);
            }
        }
        let all: Vec<usize> = (0..children.len()).collect();
        let total = rival.fee.saturating_add(Self::most(&all, &fees, &by_coin));
        paid.insert(at, total);
        total
    }

    /// The highest rate `rival` reaches together with a set of `descendants` that a
    /// mempool can hold with it, the empty set included. `by_coin` has the positions of
    /// the descendants that spend each coin.
    fn top_rate(
        rival: &Rival,
        descendants: &[&Rival],
        by_coin: &BTreeMap<OutPoint, Vec<usize>>,
    ) -> u64 {
        let alone = node_rate(rival.fee, rival.vsize);
        if descendants.len() > Self::MAX_SEARCHED {
            // No set reaches more than the best of its members.
            return descendants
                .iter()
                .map(|descendant| node_rate(descendant.fee, descendant.vsize))
                .fold(alone, u64::max);
        }
        let place: HashMap<Txid, usize> = descendants
            .iter()
            .enumerate()
            .map(|(position, descendant)| (descendant.txid, position))
            .collect();
        // Per descendant, those it shares a coin with and those it spends from.
        let mut conflicts = vec![0u32; descendants.len()];
        for spenders in by_coin.values() {
            for a in spenders {
                for b in spenders {
                    if a != b {
                        if let Some(mask) = conflicts.get_mut(*a) {
                            *mask |= 1 << b;
                        }
                    }
                }
            }
        }
        let parents: Vec<u32> = descendants
            .iter()
            .map(|descendant| {
                descendant
                    .inputs
                    .iter()
                    .filter_map(|outpoint| place.get(&outpoint.txid))
                    .fold(0u32, |mask, parent| mask | 1 << parent)
            })
            .collect();
        let mut best = alone;
        'sets: for set in 1u32..1 << descendants.len() {
            let mut fee = rival.fee;
            let mut vsize = rival.vsize;
            for (position, descendant) in descendants.iter().enumerate() {
                if set & 1 << position == 0 {
                    continue;
                }
                let apart = conflicts.get(position).is_some_and(|mask| set & mask == 0);
                let whole = parents
                    .get(position)
                    .is_some_and(|mask| set & mask == *mask);
                if !apart || !whole {
                    continue 'sets;
                }
                fee = fee.saturating_add(descendant.fee);
                vsize = vsize.saturating_add(descendant.vsize);
            }
            best = best.max(node_rate(fee, vsize));
        }
        best
    }

    /// The most the rivals `members` can pay together in one mempool, or more.
    fn most(members: &[usize], worth: &[u64], by_coin: &BTreeMap<OutPoint, Vec<usize>>) -> u64 {
        let among: HashSet<usize> = members.iter().copied().collect();
        // Groups that share no coin.
        let mut group_of: HashMap<usize, usize> = HashMap::new();
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for start in members {
            if group_of.contains_key(start) {
                continue;
            }
            let group = groups.len();
            let mut found = vec![*start];
            group_of.insert(*start, group);
            let mut next = 0;
            while let Some(member) = found.get(next).copied() {
                next += 1;
                for neighbour in Self::neighbours(member, &among, by_coin) {
                    if group_of.insert(neighbour, group).is_none() {
                        found.push(neighbour);
                    }
                }
            }
            groups.push(found);
        }
        groups
            .iter()
            .map(|group| Self::most_of_group(group, worth, by_coin))
            .fold(0, u64::saturating_add)
    }

    /// The rivals among `among` that share a coin with `member`.
    fn neighbours(
        member: usize,
        among: &HashSet<usize>,
        by_coin: &BTreeMap<OutPoint, Vec<usize>>,
    ) -> HashSet<usize> {
        by_coin
            .values()
            .filter(|spenders| spenders.contains(&member))
            .flatten()
            .copied()
            .filter(|other| *other != member && among.contains(other))
            .collect()
    }

    fn most_of_group(
        group: &[usize],
        worth: &[u64],
        by_coin: &BTreeMap<OutPoint, Vec<usize>>,
    ) -> u64 {
        let value = |member: &usize| worth.get(*member).copied().unwrap_or(0);
        if group.len() <= 1 {
            return group.iter().map(value).max().unwrap_or(0);
        }
        let among: HashSet<usize> = group.iter().copied().collect();
        if group.len() <= Self::MAX_PEELED {
            // One that conflicts with all the others is in a mempool without them.
            let alone: Vec<usize> = group
                .iter()
                .copied()
                .filter(|member| {
                    Self::neighbours(*member, &among, by_coin).len() == group.len() - 1
                })
                .collect();
            if !alone.is_empty() {
                let best = alone.iter().map(value).max().unwrap_or(0);
                let rest: Vec<usize> = group
                    .iter()
                    .copied()
                    .filter(|member| !alone.contains(member))
                    .collect();
                return best.max(Self::most(&rest, worth, by_coin));
            }
        }
        // The rivals on one coin conflict with each other: of each such set one counts.
        let mut left = among;
        let mut total = 0u64;
        while !left.is_empty() {
            let largest = by_coin
                .iter()
                .map(|(outpoint, spenders)| {
                    let here = spenders
                        .iter()
                        .filter(|member| left.contains(member))
                        .count();
                    (here, std::cmp::Reverse(*outpoint))
                })
                .max();
            let Some((_, std::cmp::Reverse(outpoint))) = largest.filter(|(here, _)| *here > 0)
            else {
                break;
            };
            let set: Vec<usize> = by_coin
                .get(&outpoint)
                .into_iter()
                .flatten()
                .copied()
                .filter(|member| left.contains(member))
                .collect();
            total = total.saturating_add(set.iter().map(value).max().unwrap_or(0));
            for member in set {
                left.remove(&member);
            }
        }
        total
    }

    /// The lowest rate at which a transaction of `weight` spending `inputs` is taken as a
    /// replacement, when one that pays `fee` at `sat_per_kwu` is not. `None` when it is,
    /// or when no rival spends the coins.
    ///
    /// It is taken when its fee covers what it pushes out and 1 sat/vB of its own size,
    /// and its rate is 1 sat/vB above the highest among them, as BDK asks of a fee bump.
    /// `weight` is the most the signed transaction weighs. Lighter, it is no larger in
    /// virtual bytes, and the same fee is no lower a rate.
    pub(super) fn short_of(
        &self,
        inputs: impl Iterator<Item = OutPoint>,
        sat_per_kwu: u64,
        fee: u64,
        weight: u64,
    ) -> Option<u64> {
        let floor = self.floor(inputs)?;
        let vsize = vsize_of(weight);
        // The first fee whose rate, rounded down, is 1 sat/vB above the top one.
        let above = u128::from(floor.top_sat_per_kvb).saturating_add(1000) * u128::from(vsize);
        let by_rate = u64::try_from(above.div_ceil(1000)).unwrap_or(u64::MAX);
        let needed = floor.fee.saturating_add(vsize).max(by_rate);
        if fee >= needed {
            return None;
        }
        // The fee at a rate is rounded up, so the lowest rate that pays `needed` is the
        // first one past what pays a satoshi less.
        let by_fee = u128::from(needed.saturating_sub(1)) * 1000 / u128::from(weight.max(1)) + 1;
        let by_fee = u64::try_from(by_fee).unwrap_or(u64::MAX);
        Some(by_fee.max(sat_per_kwu.saturating_add(1)))
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::absolute::LockTime;
    use bitcoin::hashes::Hash;
    use bitcoin::transaction::Version;
    use bitcoin::{Amount, ScriptBuf, Sequence, TxIn, TxOut, Witness};

    use super::*;

    fn coin(index: u32) -> OutPoint {
        OutPoint::new(Txid::from_byte_array([9; 32]), index)
    }

    /// A transaction spending `inputs`; `salt` makes it another one on the same coins.
    fn tx(inputs: &[OutPoint], salt: u64) -> Transaction {
        Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: inputs
                .iter()
                .map(|outpoint| TxIn {
                    previous_output: *outpoint,
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                    witness: Witness::default(),
                })
                .collect(),
            output: vec![TxOut {
                value: Amount::from_sat(1_000 + salt),
                script_pubkey: ScriptBuf::new(),
            }],
        }
    }

    fn floor_fee(stored: &[(Transaction, u64)], inputs: &[OutPoint]) -> Option<u64> {
        Rivals::new(stored.iter().map(|(tx, fee)| (tx, *fee)))
            .floor(inputs.iter().copied())
            .map(|floor| floor.fee)
    }

    /// The most any mempool asks, by trying every set of the stored transactions: a set
    /// is a mempool when no two of it share a coin and each one's stored parents are in
    /// it; it asks for the fees of those that spend a coin of `inputs` and of everything
    /// in it that spends from them.
    fn exact(stored: &[(Transaction, u64)], inputs: &[OutPoint]) -> u64 {
        let txids: Vec<Txid> = stored.iter().map(|(tx, _)| tx.compute_txid()).collect();
        let spends = |at: usize| -> Vec<OutPoint> {
            stored[at]
                .0
                .input
                .iter()
                .map(|input| input.previous_output)
                .collect()
        };
        let mut most = 0u64;
        for set in 0u32..(1 << stored.len()) {
            let members: Vec<usize> = (0..stored.len())
                .filter(|at| set & (1 << at) != 0)
                .collect();
            let apart = members.iter().all(|a| {
                members
                    .iter()
                    .all(|b| a == b || !spends(*a).iter().any(|coin| spends(*b).contains(coin)))
            });
            let whole = members.iter().all(|member| {
                spends(*member).iter().all(|coin| {
                    txids
                        .iter()
                        .position(|txid| *txid == coin.txid)
                        .is_none_or(|parent| members.contains(&parent))
                })
            });
            if !apart || !whole {
                continue;
            }
            let mut out: HashSet<usize> = members
                .iter()
                .copied()
                .filter(|member| spends(*member).iter().any(|coin| inputs.contains(coin)))
                .collect();
            loop {
                let more: Vec<usize> = members
                    .iter()
                    .copied()
                    .filter(|member| !out.contains(member))
                    .filter(|member| {
                        spends(*member)
                            .iter()
                            .any(|coin| out.iter().any(|gone| txids[*gone] == coin.txid))
                    })
                    .collect();
                if more.is_empty() {
                    break;
                }
                out.extend(more);
            }
            most = most.max(out.iter().map(|at| stored[*at].1).sum());
        }
        most
    }

    #[test]
    fn no_rival_asks_nothing() {
        let stored = [(tx(&[coin(0)], 0), 500)];
        assert_eq!(floor_fee(&stored, &[coin(1)]), None);
        assert_eq!(floor_fee(&[], &[coin(1)]), None);
    }

    #[test]
    fn a_payment_and_its_fee_bumps_ask_for_the_best_paid_of_them() {
        // Forty versions on one coin, some with a coin added.
        let stored: Vec<(Transaction, u64)> = (0..40u64)
            .map(|version| {
                let mut inputs = vec![coin(0)];
                if version % 3 == 0 {
                    inputs.push(coin(100 + version as u32));
                }
                (tx(&inputs, version), 200 + 300 * version)
            })
            .collect();
        assert_eq!(floor_fee(&stored, &[coin(0)]), Some(200 + 300 * 39));
    }

    #[test]
    fn payments_on_different_coins_add_up() {
        let mut stored = Vec::new();
        for payment in 0..3u32 {
            for version in 0..20u64 {
                stored.push((
                    tx(&[coin(payment)], u64::from(payment) * 100 + version),
                    1_000 * u64::from(payment + 1) + version,
                ));
            }
        }
        assert_eq!(
            floor_fee(&stored, &[coin(0), coin(1), coin(2)]),
            Some(1_019 + 2_019 + 3_019)
        );
        // Only the payments whose coins are spent.
        assert_eq!(floor_fee(&stored, &[coin(1)]), Some(2_019));
    }

    #[test]
    fn a_send_over_two_payments_counts_alone_against_both() {
        // Two dropped payments, and one send that spends a coin of each.
        let stored = [
            (tx(&[coin(0)], 0), 300),
            (tx(&[coin(0)], 1), 700),
            (tx(&[coin(1)], 2), 400),
            (tx(&[coin(0), coin(1)], 3), 1_500),
        ];
        // The send is in a mempool without the others.
        assert_eq!(floor_fee(&stored, &[coin(0), coin(1)]), Some(1_500));
        let stored = [
            (tx(&[coin(0)], 1), 700),
            (tx(&[coin(1)], 2), 900),
            (tx(&[coin(0), coin(1)], 3), 1_500),
        ];
        assert_eq!(floor_fee(&stored, &[coin(0), coin(1)]), Some(1_600));
    }

    #[test]
    fn a_rival_counts_with_what_spends_from_it() {
        let parent = tx(&[coin(0)], 0);
        let child = tx(&[OutPoint::new(parent.compute_txid(), 0)], 1);
        let grandchild = tx(&[OutPoint::new(child.compute_txid(), 0)], 2);
        let stored = [(parent, 141), (child, 6_570), (grandchild, 30)];
        let rivals = Rivals::new(stored.iter().map(|(tx, fee)| (tx, *fee)));
        let floor = rivals.floor([coin(0)].into_iter()).unwrap();
        assert_eq!(floor.fee, 141 + 6_570 + 30);
        // The rate to beat is what the parent reaches with its child, which is below the
        // child's own: a node weighs the child together with the parent it needs.
        let vsize = |at: usize| vsize_of(stored[at].0.weight().to_wu());
        let with_child = node_rate(141 + 6_570, vsize(0) + vsize(1));
        assert_eq!(floor.top_sat_per_kvb, with_child);
        assert!(with_child < node_rate(6_570, vsize(1)));
        // The grandchild pays less than that and would lower it.
        assert!(with_child > node_rate(141 + 6_570 + 30, vsize(0) + vsize(1) + vsize(2)));
    }

    #[test]
    fn a_rival_alone_sets_the_rate_when_what_spends_from_it_pays_less() {
        let parent = tx(&[coin(0)], 0);
        let child = tx(&[OutPoint::new(parent.compute_txid(), 0)], 1);
        let stored = [(parent, 9_000), (child, 150)];
        let rivals = Rivals::new(stored.iter().map(|(tx, fee)| (tx, *fee)));
        let floor = rivals.floor([coin(0)].into_iter()).unwrap();
        assert_eq!(floor.fee, 9_150);
        assert_eq!(
            floor.top_sat_per_kvb,
            node_rate(9_000, vsize_of(stored[0].0.weight().to_wu()))
        );
    }

    #[test]
    fn versions_of_a_child_count_once_the_best_paid() {
        // A parent and five versions of the child that paid for it, each on the
        // parent's one output: a node holds one of them.
        let parent = tx(&[coin(0)], 0);
        let output = OutPoint::new(parent.compute_txid(), 0);
        let mut stored = vec![(parent, 141)];
        for version in 1..=5u64 {
            stored.push((tx(&[output], version), 1_095 * version));
        }
        let rivals = Rivals::new(stored.iter().map(|(tx, fee)| (tx, *fee)));
        let floor = rivals.floor([coin(0)].into_iter()).unwrap();
        assert_eq!(floor.fee, 141 + 5_475);
        assert_eq!(floor.fee, exact(&stored, &[coin(0)]));
        // The rate is that of the parent with the best paid version, not with all five.
        let vsize = |at: usize| vsize_of(stored[at].0.weight().to_wu());
        assert_eq!(
            floor.top_sat_per_kvb,
            node_rate(141 + 5_475, vsize(0) + vsize(5))
        );
        // A grandchild on the fourth version counts with that version only.
        let grandchild = tx(&[OutPoint::new(stored[4].0.compute_txid(), 0)], 9);
        stored.push((grandchild, 2_000));
        assert_eq!(floor_fee(&stored, &[coin(0)]), Some(141 + 4_380 + 2_000));
        assert_eq!(
            floor_fee(&stored, &[coin(0)]),
            Some(exact(&stored, &[coin(0)]))
        );
    }

    #[test]
    fn a_child_that_spends_a_coin_of_the_new_transaction_counts_once() {
        // The child spends the parent's output and a coin of the wallet. A transaction
        // on both coins pushes out the two, and pays for each once.
        let parent = tx(&[coin(0)], 0);
        let child = tx(&[OutPoint::new(parent.compute_txid(), 0), coin(1)], 1);
        let stored = [(parent, 400), (child, 2_500)];
        assert_eq!(floor_fee(&stored, &[coin(0), coin(1)]), Some(2_900));
        assert_eq!(exact(&stored, &[coin(0), coin(1)]), 2_900);
        assert_eq!(floor_fee(&stored, &[coin(0)]), Some(2_900));
        assert_eq!(floor_fee(&stored, &[coin(1)]), Some(2_500));
    }

    /// The highest rate a transaction that shares a coin with `inputs` reaches in any
    /// mempool, together with any set of the transactions there that spend from it which
    /// holds the parents of its members.
    fn exact_rate(stored: &[(Transaction, u64)], inputs: &[OutPoint]) -> u64 {
        let txids: Vec<Txid> = stored.iter().map(|(tx, _)| tx.compute_txid()).collect();
        let spends = |at: usize| -> Vec<OutPoint> {
            stored[at]
                .0
                .input
                .iter()
                .map(|input| input.previous_output)
                .collect()
        };
        let parents = |at: usize| -> Vec<usize> {
            spends(at)
                .iter()
                .filter_map(|coin| txids.iter().position(|txid| *txid == coin.txid))
                .collect()
        };
        let mut best = 0u64;
        for set in 1u32..(1 << stored.len()) {
            let members: Vec<usize> = (0..stored.len())
                .filter(|at| set & (1 << at) != 0)
                .collect();
            let apart = members.iter().all(|a| {
                members
                    .iter()
                    .all(|b| a == b || !spends(*a).iter().any(|coin| spends(*b).contains(coin)))
            });
            // One member shares a coin with the new transaction, and every other one
            // descends from it through members.
            let roots: Vec<usize> = members
                .iter()
                .copied()
                .filter(|member| spends(*member).iter().any(|coin| inputs.contains(coin)))
                .collect();
            if !apart || roots.is_empty() {
                continue;
            }
            for root in roots {
                let whole = members.iter().all(|member| {
                    *member == root
                        || (!parents(*member).is_empty()
                            && parents(*member)
                                .iter()
                                .all(|parent| members.contains(parent)))
                });
                let mut reached: HashSet<usize> = HashSet::from([root]);
                loop {
                    let more: Vec<usize> = members
                        .iter()
                        .copied()
                        .filter(|member| !reached.contains(member))
                        .filter(|member| parents(*member).iter().any(|p| reached.contains(p)))
                        .collect();
                    if more.is_empty() {
                        break;
                    }
                    reached.extend(more);
                }
                if !whole || reached.len() != members.len() {
                    continue;
                }
                let fee: u64 = members.iter().map(|at| stored[*at].1).sum();
                let vsize: u64 = members
                    .iter()
                    .map(|at| vsize_of(stored[*at].0.weight().to_wu()))
                    .sum();
                best = best.max(node_rate(fee, vsize));
            }
        }
        best
    }

    #[test]
    fn the_rate_asked_is_never_below_what_a_transaction_reaches_with_what_spends_from_it() {
        let mut above = 0;
        let mut with_descendants = 0;
        for seed in 1..=3_000u64 {
            let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let count = 1 + dice.below(9) as usize;
            let mut stored: Vec<(Transaction, u64)> = Vec::new();
            for salt in 0..count {
                let mut inputs: Vec<OutPoint> = Vec::new();
                for _ in 0..=dice.below(2) {
                    let outpoint = if !stored.is_empty() && dice.below(2) == 0 {
                        let parent = dice.below(stored.len() as u64) as usize;
                        OutPoint::new(stored[parent].0.compute_txid(), 0)
                    } else {
                        coin(dice.below(4) as u32)
                    };
                    if !inputs.contains(&outpoint) {
                        inputs.push(outpoint);
                    }
                }
                stored.push((tx(&inputs, salt as u64), 100 + dice.below(5_000)));
            }
            let spent: Vec<OutPoint> = (0..4u32).filter(|_| dice.below(2) == 0).map(coin).collect();
            let rivals = Rivals::new(stored.iter().map(|(tx, fee)| (tx, *fee)));
            let Some(floor) = rivals.floor(spent.iter().copied()) else {
                continue;
            };
            let exact = exact_rate(&stored, &spent);
            assert!(
                floor.top_sat_per_kvb >= exact,
                "seed {seed}: asks {}, a transaction reaches {exact}",
                floor.top_sat_per_kvb
            );
            // Never above the best rate of any single stored transaction either.
            let single = stored
                .iter()
                .map(|(tx, fee)| node_rate(*fee, vsize_of(tx.weight().to_wu())))
                .max()
                .unwrap();
            assert!(floor.top_sat_per_kvb <= single, "seed {seed}");
            if floor.top_sat_per_kvb > exact {
                above += 1;
            }
            if stored.len() > 3 {
                with_descendants += 1;
            }
        }
        // It is that rate, except where a transaction descends from the rival through
        // one that is counted on its own.
        assert!(with_descendants > 1_500, "{with_descendants}");
        assert!(above < 300, "{above}");
    }

    #[test]
    fn the_minimum_rate_pays_the_fee_and_beats_the_rate() {
        let stored = [(tx(&[coin(0)], 0), 5_000)];
        let rival_vsize = vsize_of(stored[0].0.weight().to_wu());
        let rivals = Rivals::new(stored.iter().map(|(tx, fee)| (tx, *fee)));
        let top = node_rate(5_000, rival_vsize);
        let fee_at =
            |rate: u64, weight: u64| (u128::from(rate) * u128::from(weight)).div_ceil(1000) as u64;
        // A transaction lighter than the rival: the fee decides.
        let min = rivals
            .short_of([coin(0)].into_iter(), 1_000, 200, 200)
            .unwrap();
        assert_eq!(fee_at(min, 200), 5_000 + 50);
        assert!(fee_at(min - 1, 200) < 5_000 + 50);
        assert_eq!(
            rivals.short_of([coin(0)].into_iter(), min, fee_at(min, 200), 200),
            None
        );
        // A heavy one pays the fee at a low rate, and still has to beat the rate, by
        // 1 sat/vB as a node counts it: over the weight rounded up to virtual bytes.
        for weight in [100_000u64, 100_001, 100_002, 100_003] {
            let vsize = vsize_of(weight);
            let min = rivals
                .short_of([coin(0)].into_iter(), 250, 500_000, weight)
                .unwrap();
            let fee = fee_at(min, weight);
            assert!(node_rate(fee, vsize) >= top + 1_000, "{weight}");
            let below = fee_at(min - 1, weight);
            assert!(node_rate(below, vsize) < top + 1_000, "{weight}");
            assert_eq!(
                rivals.short_of([coin(0)].into_iter(), min, fee, weight),
                None
            );
            assert_eq!(
                rivals.short_of([coin(0)].into_iter(), min - 1, below, weight),
                Some(min)
            );
        }
        assert_eq!(
            rivals.short_of([coin(1)].into_iter(), 250, 1, 600),
            None,
            "no rival on the coin"
        );
    }

    #[test]
    fn a_rate_is_beaten_over_virtual_bytes_not_weight_units() {
        // A rival of 561 units is 141 virtual bytes for a node, which is 564 units. At
        // 400 sat/vB a replacement of 437 units, 110 virtual bytes, that pays 1 sat/vB
        // more over its weight pays less than that over its size.
        let rival = tx(&[coin(0), coin(1), coin(2)], 0);
        let rival_vsize = vsize_of(rival.weight().to_wu());
        let stored = [(rival, 400 * rival_vsize)];
        let rivals = Rivals::new(stored.iter().map(|(tx, fee)| (tx, *fee)));
        let top = node_rate(stored[0].1, rival_vsize);
        assert_eq!(top, 400_000);
        let weight = 4 * 1_000 - 3;
        let over_weight = (u128::from(top / 4 + 251) * u128::from(weight)).div_ceil(1000) as u64;
        assert!(node_rate(over_weight, vsize_of(weight)) < top + 1_000);
        let min = rivals
            .short_of([coin(0)].into_iter(), top / 4 + 251, over_weight, weight)
            .unwrap();
        let fee = (u128::from(min) * u128::from(weight)).div_ceil(1000) as u64;
        assert!(node_rate(fee, vsize_of(weight)) >= top + 1_000);
    }

    /// A small deterministic generator.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % bound
        }
    }

    #[test]
    fn the_fee_asked_is_never_below_what_a_mempool_can_hold() {
        for seed in 1..=3_000u64 {
            let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let count = 1 + dice.below(11) as usize;
            let mut stored: Vec<(Transaction, u64)> = Vec::new();
            for salt in 0..count {
                let mut inputs: Vec<OutPoint> = Vec::new();
                for _ in 0..=dice.below(3) {
                    // A coin of the wallet, or an output of an earlier stored transaction.
                    let outpoint = if !stored.is_empty() && dice.below(4) == 0 {
                        let parent = dice.below(stored.len() as u64) as usize;
                        OutPoint::new(stored[parent].0.compute_txid(), 0)
                    } else {
                        coin(dice.below(5) as u32)
                    };
                    if !inputs.contains(&outpoint) {
                        inputs.push(outpoint);
                    }
                }
                stored.push((tx(&inputs, salt as u64), 100 + dice.below(5_000)));
            }
            let spent: Vec<OutPoint> = (0..5u32).filter(|_| dice.below(2) == 0).map(coin).collect();
            let exact = exact(&stored, &spent);
            let asked = floor_fee(&stored, &spent).unwrap_or(0);
            assert!(
                asked >= exact,
                "seed {seed}: asks {asked}, a mempool can hold {exact}"
            );
        }
    }

    #[test]
    fn the_fee_asked_is_exact_for_payments_with_fee_bumps_and_sends_over_them() {
        for seed in 1..=1_500u64 {
            let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            // Up to three payments, each on its own coin with a few bumps, some of which
            // add a coin no other transaction spends.
            let payments = 1 + dice.below(3) as u32;
            let mut stored: Vec<(Transaction, u64)> = Vec::new();
            let mut salt = 0u64;
            for payment in 0..payments {
                for version in 0..=dice.below(3) {
                    let mut inputs = vec![coin(payment)];
                    if dice.below(3) == 0 {
                        inputs.push(coin(100 + salt as u32));
                    }
                    salt += 1;
                    stored.push((tx(&inputs, salt), 100 + 500 * version + dice.below(400)));
                }
            }
            // Sometimes a send forced onto all of them, with its own bump.
            if dice.below(2) == 0 {
                let all: Vec<OutPoint> = (0..payments).map(coin).collect();
                for _ in 0..=dice.below(2) {
                    salt += 1;
                    stored.push((tx(&all, salt), 100 + dice.below(6_000)));
                }
            }
            let spent: Vec<OutPoint> = (0..payments).map(coin).collect();
            assert_eq!(
                floor_fee(&stored, &spent),
                Some(exact(&stored, &spent)),
                "seed {seed}"
            );
        }
    }

    #[test]
    fn many_rivals_take_no_time() {
        let stored: Vec<(Transaction, u64)> = (0..400u64)
            .map(|version| {
                (
                    tx(&[coin(0), coin((version % 7) as u32 + 1)], version),
                    version,
                )
            })
            .collect();
        let started = std::time::Instant::now();
        assert_eq!(floor_fee(&stored, &[coin(0)]), Some(399));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }
}
