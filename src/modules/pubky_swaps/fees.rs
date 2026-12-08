//! A claim's maximum fee is part of the quoted debit. No replacement may spend another
//! wallet input, decrease the contact's output or exceed the amount reserved by that quote.
use bitcoin::Script;
use serde::{Deserialize, Serialize};
use swap_common::onchain::{
    deadline_fee_rate, fee_rate_cap, ABSOLUTE_MAX_FEE_RATE_SAT_VB, DEFAULT_MAX_FEE_BPS,
};
use swap_common::timelock::CLAIM_ABORT_MARGIN;

use super::PubkySwapError;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ClaimFees {
    pub change_address: String,
    pub initial_rate: u64,
    /// Last signed fee and tip, synced with the transaction before each broadcast.
    pub last: Option<Attempt>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Attempt {
    pub fee_sat: u64,
    pub height: u32,
}

impl ClaimFees {
    pub fn reserve(&self, amount: u64, size: u64, change: &Script) -> Result<u64, PubkySwapError> {
        // Leave room for several replacements, bounded by swap-common's share and rate limits.
        let rate = self.initial_rate;
        let cap = fee_rate_cap(
            amount,
            size,
            DEFAULT_MAX_FEE_BPS,
            ABSOLUTE_MAX_FEE_RATE_SAT_VB,
            0,
        );
        let budget = cap.min(rate.saturating_mul(4)).saturating_mul(size);
        if rate == 0 || !has_headroom(rate, budget, size, change) {
            return Err(PubkySwapError::invalid("insufficient claim fee reserve"));
        }
        Ok(budget)
    }

    /// Only a published claim can be bumped. Until then a missing or excessive estimate must
    /// leave the preimage private. After publication keep competing even if estimates go away.
    #[allow(clippy::too_many_arguments)]
    pub fn next(
        &self,
        budget: u64,
        size: u64,
        change: &Script,
        tip: u32,
        timeout: u32,
        estimate: Option<u64>,
        published: bool,
    ) -> Result<Attempt, PubkySwapError> {
        let last = self.last.filter(|_| published);
        let Some(last) = last else {
            if published {
                // A recovered settled hold has already exposed its secret. Never let
                // a missing estimate stop a rescue, even at the reserve ceiling.
                let rate = estimate.unwrap_or(self.initial_rate).max(self.initial_rate);
                let fee_sat = if timeout.saturating_sub(tip) <= CLAIM_ABORT_MARGIN {
                    budget
                } else {
                    rate.saturating_mul(size).min(budget)
                };
                return Ok(Attempt {
                    fee_sat,
                    height: tip,
                });
            }
            let rate = estimate
                .ok_or_else(|| PubkySwapError::chain("no current claim fee estimate"))?
                .max(self.initial_rate);
            if !has_headroom(rate, budget, size, change) {
                return Err(PubkySwapError::chain(
                    "claim fee estimate leaves no replacement reserve",
                ));
            }
            return Ok(Attempt {
                fee_sat: rate * size,
                height: tip,
            });
        };
        if last.fee_sat >= budget || tip <= last.height {
            return Ok(last);
        }
        let previous = last.fee_sat.div_ceil(size);
        let deadline = timeout.saturating_sub(CLAIM_ABORT_MARGIN);
        let rate = deadline_fee_rate(
            tip,
            Some(deadline),
            previous,
            &|_| estimate,
            1,
            budget / size,
        );
        let mut fee_sat = rate.saturating_mul(size).min(budget);
        // Never strand dust. At the cap omit change and pay only the contact.
        if budget - fee_sat < change.minimal_non_dust().to_sat() {
            fee_sat = budget;
        }
        if fee_sat <= last.fee_sat {
            return Ok(last);
        }
        Ok(Attempt {
            fee_sat,
            height: tip,
        })
    }
}

fn has_headroom(rate: u64, budget: u64, size: u64, change: &Script) -> bool {
    let reserve = change.minimal_non_dust().to_sat().max(size);
    rate.saturating_mul(size).saturating_add(reserve) <= budget
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::ScriptBuf;

    fn plan() -> ClaimFees {
        ClaimFees {
            change_address: String::new(),
            initial_rate: 2,
            last: None,
        }
    }

    fn change() -> ScriptBuf {
        ScriptBuf::from_bytes([&[0, 20][..], &[1; 20]].concat())
    }

    #[test]
    fn quote_caps_exposure_and_never_reveals_without_room_for_a_replacement() {
        let mut fees = plan();
        let change = change();
        let budget = fees.reserve(20_000, 170, &change).unwrap();
        assert_eq!(budget, 1360);
        assert!(fees.reserve(999, 170, &change).is_err());
        assert!(fees
            .next(budget, 170, &change, 100, 150, None, false)
            .is_err());
        assert!(fees
            .next(budget, 170, &change, 100, 150, Some(7), false)
            .is_err());
        fees.initial_rate = u64::MAX;
        assert!(fees.reserve(u64::MAX, 170, &change).is_err());
        fees.initial_rate = 0;
        assert!(fees.reserve(20_000, 170, &change).is_err());
    }

    #[test]
    fn survives_restart_without_spending_the_budget_on_each_poll() {
        let change = change();
        let mut fees = plan();
        let first = fees
            .next(1360, 170, &change, 100, 150, Some(2), false)
            .unwrap();
        assert_eq!(first.fee_sat, 340);
        fees.last = Some(first);
        let mut fees: ClaimFees =
            serde_json::from_str(&serde_json::to_string(&fees).unwrap()).unwrap();
        for height in [99, 100] {
            assert_eq!(
                fees.next(1360, 170, &change, height, 150, Some(50), true)
                    .unwrap(),
                first
            );
        }
        let bumped = fees
            .next(1360, 170, &change, 101, 150, Some(5), true)
            .unwrap();
        assert_eq!(bumped.fee_sat, 850);
        fees.last = Some(bumped);
        assert_eq!(
            fees.next(1360, 170, &change, 102, 150, None, true)
                .unwrap()
                .fee_sat,
            1360
        );
        assert_eq!(
            fees.next(1360, 170, &change, 145, 150, Some(u64::MAX), true)
                .unwrap()
                .fee_sat,
            1360
        );
        assert_eq!(
            fees.next(1360, 170, &change, 145, 150, None, true)
                .unwrap()
                .fee_sat,
            1360
        );
    }
}
