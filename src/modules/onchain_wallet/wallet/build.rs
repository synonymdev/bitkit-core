//! Laying out a transaction: which outputs it has and what fee it pays, from its inputs, its
//! payments and a fee rate. Nothing here touches the wallets or signs.

use bitcoin::absolute::LockTime;
use bitcoin::transaction::Version;
use bitcoin::{Amount, FeeRate, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Witness};

/// An output of this wallet that a transaction may spend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Coin {
    pub outpoint: OutPoint,
    pub txout: TxOut,
    /// The most its script signature and witness can weigh.
    pub satisfaction_wu: u64,
}

/// An input without its signature: 36 bytes of outpoint, 4 of sequence, 1 of script length.
const BARE_INPUT_WU: u64 = 41 * 4;

impl Coin {
    pub(super) fn value(&self) -> u64 {
        self.txout.value.to_sat()
    }

    /// What the signed input adds to a transaction, at most.
    pub(super) fn weight(&self) -> u64 {
        // One more unit for the count of witness items.
        BARE_INPUT_WU + 1 + self.satisfaction_wu
    }

    /// Whether spending the coin at `rate` brings more than it costs.
    pub(super) fn is_economical(&self, rate: FeeRate) -> bool {
        self.value() > fee_at(rate, self.weight())
    }

    /// What the coin brings at `rate` after the fee of spending it. Coins are compared by
    /// this: of two that hold about the same, the one with the lighter signature pays more.
    pub(super) fn effective_value(&self, rate: FeeRate) -> u64 {
        self.value().saturating_sub(fee_at(rate, self.weight()))
    }
}

/// The fee of `weight` units at `rate`, rounded up.
pub(super) fn fee_at(rate: FeeRate, weight: u64) -> u64 {
    let fee = u128::from(rate.to_sat_per_kwu()) * u128::from(weight);
    u64::try_from(fee.div_ceil(1000)).unwrap_or(u64::MAX)
}

fn unsigned_inputs(inputs: &[Coin]) -> Vec<TxIn> {
    inputs
        .iter()
        .map(|coin| TxIn {
            previous_output: coin.outpoint,
            script_sig: ScriptBuf::new(),
            // Every transaction of this wallet can be replaced with a higher fee.
            sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
            witness: Witness::default(),
        })
        .collect()
}

/// The most the transaction can weigh once signed. A signature is often a byte or two
/// shorter than assumed here, so the real weight is this or a little less, never more.
pub(super) fn signed_weight(inputs: &[Coin], outputs: &[TxOut]) -> u64 {
    let unsigned = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: unsigned_inputs(inputs),
        output: outputs.to_vec(),
    };
    // The segwit marker and flag, then per input its signature and witness count.
    let signatures: u64 = inputs
        .iter()
        .map(|coin| 1 + coin.satisfaction_wu)
        .fold(0, u64::saturating_add);
    unsigned
        .weight()
        .to_wu()
        .saturating_add(2)
        .saturating_add(signatures)
}

/// Where the value left after the payments and the fee goes.
#[derive(Debug, Clone, Copy)]
pub(super) enum Remainder<'a> {
    /// A change output when it is worth one, else the miner gets the little that is left.
    Change(&'a ScriptBuf),
    /// An output that must exist: the transaction is short when it would be dust.
    Required(&'a ScriptBuf),
}

/// The fee a transaction must pay at least.
#[derive(Debug, Clone, Copy)]
pub(super) struct FeeRule {
    pub rate: FeeRate,
    /// The fee of the transaction this one replaces. A replacement pays that, plus
    /// 1 sat/vB for its own relay (BIP 125 rules 3 and 4).
    pub replaced_fee: Option<u64>,
}

impl FeeRule {
    pub(super) fn fee_for(&self, weight: u64) -> u64 {
        let by_rate = fee_at(self.rate, weight);
        match self.replaced_fee {
            Some(replaced) => by_rate.max(replaced.saturating_add(weight.div_ceil(4))),
            None => by_rate,
        }
    }
}

/// A transaction laid out and not yet signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Plan {
    pub outputs: Vec<TxOut>,
    pub fee: u64,
    /// The signed weight the fee was set for.
    pub weight: u64,
    /// The position and value of the remainder output, when there is one.
    pub remainder: Option<(usize, u64)>,
}

/// The inputs do not cover the payments, the fee and, where one is required, a remainder
/// output above dust.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Short;

/// Lays out a transaction that spends all of `inputs`, pays `payments` in their order and
/// puts the remainder at position `remainder_at` among the outputs.
pub(super) fn plan(
    inputs: &[Coin],
    payments: &[TxOut],
    remainder: Remainder<'_>,
    remainder_at: usize,
    rule: FeeRule,
) -> Result<Plan, Short> {
    if inputs.is_empty() {
        return Err(Short);
    }
    let mut available = 0u64;
    for coin in inputs {
        available = available.checked_add(coin.value()).ok_or(Short)?;
    }
    let mut paid = 0u64;
    for payment in payments {
        paid = paid.checked_add(payment.value.to_sat()).ok_or(Short)?;
    }

    let (script, required) = match remainder {
        Remainder::Change(script) => (script, false),
        Remainder::Required(script) => (script, true),
    };
    let position = remainder_at.min(payments.len());
    let mut outputs = payments.to_vec();
    outputs.insert(
        position,
        TxOut {
            value: Amount::ZERO,
            script_pubkey: script.clone(),
        },
    );
    let weight = signed_weight(inputs, &outputs);
    let fee = rule.fee_for(weight);
    let left = paid
        .checked_add(fee)
        .and_then(|needed| available.checked_sub(needed));
    if let Some(left) = left.filter(|left| *left >= script.minimal_non_dust().to_sat()) {
        if let Some(output) = outputs.get_mut(position) {
            output.value = Amount::from_sat(left);
        }
        return Ok(Plan {
            outputs,
            fee,
            weight,
            remainder: Some((position, left)),
        });
    }
    if required || payments.is_empty() {
        return Err(Short);
    }

    // No change: what is left over the fee goes to the miner. It is less than a change
    // output's dust limit plus the fee of having one.
    let weight = signed_weight(inputs, payments);
    let needed = paid.checked_add(rule.fee_for(weight)).ok_or(Short)?;
    if available < needed {
        return Err(Short);
    }
    Ok(Plan {
        outputs: payments.to_vec(),
        fee: available - paid,
        weight,
        remainder: None,
    })
}

/// The unsigned transaction of a plan.
pub(super) fn unsigned(inputs: &[Coin], plan: &Plan, lock_height: u32) -> Transaction {
    Transaction {
        version: Version::TWO,
        // As BDK and Bitcoin Core: valid from the next block on, so a miner gains nothing
        // from reorganising the chain to take the fee.
        lock_time: LockTime::from_height(lock_height).unwrap_or(LockTime::ZERO),
        input: unsigned_inputs(inputs),
        output: plan.outputs.clone(),
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::hashes::Hash;
    use bitcoin::{Txid, WPubkeyHash};

    use super::*;

    fn script(byte: u8) -> ScriptBuf {
        ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([byte; 20]))
    }

    fn coin(index: u32, value: u64) -> Coin {
        Coin {
            outpoint: OutPoint::new(Txid::from_byte_array([7; 32]), index),
            txout: TxOut {
                value: Amount::from_sat(value),
                script_pubkey: script(1),
            },
            satisfaction_wu: 108,
        }
    }

    fn payment(value: u64) -> TxOut {
        TxOut {
            value: Amount::from_sat(value),
            script_pubkey: script(2),
        }
    }

    fn at(sat_per_kwu: u64) -> FeeRule {
        FeeRule {
            rate: FeeRate::from_sat_per_kwu(sat_per_kwu),
            replaced_fee: None,
        }
    }

    #[test]
    fn a_coin_is_worth_spending_when_it_holds_more_than_its_input_costs() {
        // 41 bytes of input and 109 units of witness: 273 weight units.
        let coin = coin(0, 600);
        assert_eq!(coin.weight(), 273);
        assert!(coin.is_economical(FeeRate::from_sat_per_kwu(250)));
        // 273 units cost 599 sats at 2,194 sat/kwu and 600 at 2,195: nothing is left then.
        assert!(coin.is_economical(FeeRate::from_sat_per_kwu(2_194)));
        assert!(!coin.is_economical(FeeRate::from_sat_per_kwu(2_195)));
    }

    #[test]
    fn change_is_made_when_it_is_worth_an_output_and_goes_to_the_fee_when_not() {
        let inputs = [coin(0, 100_000)];
        let change = script(3);
        let with_change = signed_weight(&inputs, &[payment(0), payment(0)]);
        let without = signed_weight(&inputs, &[payment(0)]);
        let dust = change.minimal_non_dust().to_sat();
        let fee = fee_at(FeeRate::from_sat_per_kwu(500), with_change);

        // Exactly the dust limit left: a change output of that.
        let amount = 100_000 - fee - dust;
        let plan = super::plan(
            &inputs,
            &[payment(amount)],
            Remainder::Change(&change),
            1,
            at(500),
        )
        .unwrap();
        assert_eq!(plan.remainder, Some((1, dust)));
        assert_eq!(plan.fee, fee);
        assert_eq!(plan.weight, with_change);
        assert_eq!(plan.outputs.len(), 2);
        assert_eq!(plan.outputs[1].script_pubkey, change);

        // One satoshi less: no output, and the miner gets what is left.
        let plan = super::plan(
            &inputs,
            &[payment(amount + 1)],
            Remainder::Change(&change),
            1,
            at(500),
        )
        .unwrap();
        assert_eq!(plan.remainder, None);
        assert_eq!(plan.outputs, vec![payment(amount + 1)]);
        assert_eq!(plan.fee, 100_000 - amount - 1);
        assert_eq!(plan.weight, without);

        // The payment and the fee of a transaction without change, to the satoshi.
        let bare_fee = fee_at(FeeRate::from_sat_per_kwu(500), without);
        let all = 100_000 - bare_fee;
        let plan = super::plan(
            &inputs,
            &[payment(all)],
            Remainder::Change(&change),
            0,
            at(500),
        )
        .unwrap();
        assert_eq!((plan.fee, plan.remainder), (bare_fee, None));
        assert_eq!(
            super::plan(
                &inputs,
                &[payment(all + 1)],
                Remainder::Change(&change),
                0,
                at(500)
            ),
            Err(Short)
        );
    }

    #[test]
    fn the_change_position_is_the_one_asked_for() {
        let inputs = [coin(0, 100_000)];
        let change = script(3);
        let payments = [payment(10_000), payment(20_000)];
        for position in 0..=2 {
            let plan = super::plan(
                &inputs,
                &payments,
                Remainder::Change(&change),
                position,
                at(250),
            )
            .unwrap();
            assert_eq!(plan.outputs[position].script_pubkey, change);
            let others: Vec<TxOut> = plan
                .outputs
                .iter()
                .filter(|output| output.script_pubkey != change)
                .cloned()
                .collect();
            assert_eq!(others, payments);
        }
    }

    #[test]
    fn a_required_remainder_takes_everything_or_fails() {
        let destination = script(4);
        let inputs = [coin(0, 50_000), coin(1, 30_000)];
        let weight = signed_weight(&inputs, &[payment(0)]);
        let plan = super::plan(
            &inputs,
            &[],
            Remainder::Required(&destination),
            0,
            at(1_000),
        )
        .unwrap();
        assert_eq!(plan.fee, fee_at(FeeRate::from_sat_per_kwu(1_000), weight));
        assert_eq!(plan.remainder, Some((0, 80_000 - plan.fee)));
        assert_eq!(plan.outputs.len(), 1);

        // What is left would be dust.
        let small = [coin(0, 400)];
        assert_eq!(
            super::plan(&small, &[], Remainder::Required(&destination), 0, at(250)),
            Err(Short)
        );
        assert_eq!(
            super::plan(&[], &[], Remainder::Required(&destination), 0, at(250)),
            Err(Short)
        );
    }

    #[test]
    fn a_replacement_pays_for_its_own_relay_on_top_of_what_it_replaces() {
        let inputs = [coin(0, 100_000)];
        let change = script(3);
        let weight = signed_weight(&inputs, &[payment(0), payment(0)]);
        // By rate alone the fee would be under the replaced one.
        let rule = FeeRule {
            rate: FeeRate::from_sat_per_kwu(500),
            replaced_fee: Some(5_000),
        };
        let plan = super::plan(
            &inputs,
            &[payment(40_000)],
            Remainder::Change(&change),
            1,
            rule,
        )
        .unwrap();
        assert_eq!(plan.fee, 5_000 + weight.div_ceil(4));
        // A high rate decides on its own.
        let rule = FeeRule {
            rate: FeeRate::from_sat_per_kwu(50_000),
            replaced_fee: Some(5_000),
        };
        assert_eq!(
            rule.fee_for(weight),
            fee_at(FeeRate::from_sat_per_kwu(50_000), weight)
        );
    }

    #[test]
    fn the_unsigned_transaction_signals_replacement_and_locks_to_the_tip() {
        let inputs = [coin(0, 50_000), coin(1, 30_000)];
        let destination = script(4);
        let plan =
            super::plan(&inputs, &[], Remainder::Required(&destination), 0, at(250)).unwrap();
        let tx = unsigned(&inputs, &plan, 812_345);
        assert_eq!(tx.version, Version::TWO);
        assert_eq!(tx.lock_time, LockTime::from_height(812_345).unwrap());
        assert_eq!(tx.input.len(), 2);
        assert!(tx
            .input
            .iter()
            .all(|input| input.sequence == Sequence::ENABLE_RBF_NO_LOCKTIME));
        assert_eq!(tx.output, plan.outputs);
        // The planned weight is the unsigned one plus the signatures.
        assert_eq!(plan.weight, tx.weight().to_wu() + 2 + 2 * 109);
    }
}
