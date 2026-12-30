//! Picking coins with BDK's selection algorithms, from coins whose weights are known.
//! Nothing here reads the wallets, so a selection costs the same whatever their size.

use bdk_wallet::coin_selection::{
    BranchAndBoundCoinSelection, CoinSelectionAlgorithm, CoinSelectionResult, InsufficientFunds,
    LargestFirstCoinSelection, OldestFirstCoinSelection, SingleRandomDraw,
};
use bdk_wallet::{LocalOutput, Utxo, WeightedUtxo};
use bitcoin::{Amount, FeeRate, OutPoint, Script, ScriptBuf, TxOut, Weight};
use rand::RngCore;

use super::super::types::OnchainCoinSelectionAlgorithm;
use super::build::{fee_at, Coin};

/// The parts of a transaction that do not grow with its inputs: version, lock time, the
/// two counts and the segwit marker and flag.
const ENVELOPE_WU: u64 = 42;

/// A coin a selection may pick: how BDK sees it, and what its input weighs.
#[derive(Debug, Clone)]
pub(super) struct Candidate {
    pub coin: Coin,
    pub output: LocalOutput,
}

impl Candidate {
    fn weighted(&self) -> WeightedUtxo {
        WeightedUtxo {
            satisfaction_weight: Weight::from_wu(self.coin.satisfaction_wu),
            utxo: Utxo::Local(self.output.clone()),
        }
    }
}

/// Stands where Branch and Bound keeps the algorithm it falls back to, so that finding no
/// match is an answer and not a draw at random.
#[derive(Debug, Clone, Copy)]
struct NoFallback;

impl CoinSelectionAlgorithm for NoFallback {
    fn coin_select<R: RngCore>(
        &self,
        _required_utxos: Vec<WeightedUtxo>,
        _optional_utxos: Vec<WeightedUtxo>,
        _fee_rate: FeeRate,
        target_amount: Amount,
        _drain_script: &Script,
        _rand: &mut R,
    ) -> Result<CoinSelectionResult, InsufficientFunds> {
        Err(InsufficientFunds {
            needed: target_amount,
            available: Amount::ZERO,
        })
    }
}

/// What a selection must cover besides the inputs' own fees: the amount and the fee of
/// the envelope and the recipient's output. `None` when that is more than all bitcoin.
fn target(amount_sats: u64, recipient: &ScriptBuf, rate: FeeRate) -> Option<Amount> {
    let output = TxOut {
        value: Amount::ZERO,
        script_pubkey: recipient.clone(),
    };
    let overhead = ENVELOPE_WU.checked_add(output.weight().to_wu())?;
    let sats = amount_sats.checked_add(fee_at(rate, overhead))?;
    (sats <= Amount::MAX_MONEY.to_sat()).then(|| Amount::from_sat(sats))
}

/// The bytes of an output that pays `script`.
fn output_size(script: &Script) -> u64 {
    TxOut {
        value: Amount::ZERO,
        script_pubkey: script.to_owned(),
    }
    .size() as u64
}

fn outpoints(result: CoinSelectionResult) -> Vec<OutPoint> {
    result.selected.iter().map(|utxo| utxo.outpoint()).collect()
}

/// The coins Branch and Bound finds that pay `amount_sats` to `recipient` with nothing
/// worth a change output left over, or `None` when there is no such set. The same
/// candidates in the same order give the same answer.
pub(super) fn exact_match(
    candidates: &[Candidate],
    amount_sats: u64,
    recipient: &ScriptBuf,
    change: &ScriptBuf,
    rate: FeeRate,
) -> Option<Vec<OutPoint>> {
    let target = target(amount_sats, recipient, rate)?;
    let selection = BranchAndBoundCoinSelection::new(output_size(change), NoFallback);
    selection
        .coin_select(
            Vec::new(),
            candidates.iter().map(Candidate::weighted).collect(),
            rate,
            target,
            change,
            // Branch and Bound itself draws nothing.
            &mut rand::rngs::mock::StepRng::new(0, 0),
        )
        .ok()
        .map(outpoints)
}

/// The coins `algorithm` picks to pay `amount_sats` to `recipient`. Where the algorithm
/// finds nothing, largest first decides whether the coins can pay at all: it spends the
/// fewest inputs for a value.
pub(super) fn with_algorithm(
    candidates: &[Candidate],
    amount_sats: u64,
    recipient: &ScriptBuf,
    change: &ScriptBuf,
    rate: FeeRate,
    algorithm: OnchainCoinSelectionAlgorithm,
) -> Option<Vec<OutPoint>> {
    let target = target(amount_sats, recipient, rate)?;
    let weighted = || -> Vec<WeightedUtxo> { candidates.iter().map(Candidate::weighted).collect() };
    let mut rng = rand::rngs::OsRng;
    let picked = match algorithm {
        OnchainCoinSelectionAlgorithm::BranchAndBound => BranchAndBoundCoinSelection::<
            SingleRandomDraw,
        >::default()
        .coin_select(Vec::new(), weighted(), rate, target, change, &mut rng),
        OnchainCoinSelectionAlgorithm::LargestFirst => LargestFirstCoinSelection.coin_select(
            Vec::new(),
            weighted(),
            rate,
            target,
            change,
            &mut rng,
        ),
        OnchainCoinSelectionAlgorithm::OldestFirst => OldestFirstCoinSelection.coin_select(
            Vec::new(),
            weighted(),
            rate,
            target,
            change,
            &mut rng,
        ),
        OnchainCoinSelectionAlgorithm::SingleRandomDraw => {
            SingleRandomDraw.coin_select(Vec::new(), weighted(), rate, target, change, &mut rng)
        }
    };
    picked
        .or_else(|_| {
            LargestFirstCoinSelection.coin_select(
                Vec::new(),
                weighted(),
                rate,
                target,
                change,
                &mut rng,
            )
        })
        .ok()
        .map(outpoints)
}
