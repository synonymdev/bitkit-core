use serde::{Deserialize, Serialize};

pub use crate::modules::paykit_route::{
    PaykitEndpoint, PaykitRoute, PaykitRouteRequest, ServiceRouteLeg,
};

/// A `swap/1` edge from a provider's offer, in Paykit Capabilities terms: the payment endpoint
/// the owner pays from, the endpoint the route delivers to, its bounds and its indicative fee.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct SwapRouteEdge {
    pub provider_pubky: String,
    pub offer_id: String,
    /// `reverse` (Lightning to on-chain) or `submarine` (on-chain to Lightning).
    pub direction: String,
    /// Payment Endpoint Identifier the owner pays with, such as `btc-lightning-bolt11`.
    pub from_endpoint: String,
    /// Payment Endpoint Identifier the route delivers to, such as `btc-regtest-p2wpkh`.
    pub to_endpoint: String,
    /// The minimum the provider enforces, not its configured floor.
    pub min_sat: u64,
    pub max_sat: u64,
    pub base_fee_sat: u64,
    pub fee_ppm: u64,
    pub onchain_fee_sat: u64,
    /// Atomicity class of the edge. Pubky Swaps legs are always `hash`.
    pub atomicity: String,
    pub fund_within_secs: u64,
}

/// A firm `swap/1` quote for one route, with everything the review screen shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct PubkySwapRouteQuote {
    pub provider_pubky: String,
    /// The wallet's id for this route, which `pubky_swaps_commit_route` takes. The provider's own
    /// quote id stays inside bitkit-core.
    pub quote_id: String,
    /// The contact endpoint the swap delivers to.
    pub endpoint: PaykitEndpoint,
    /// What the contact receives.
    pub delivered_sat: u64,
    /// The provider locks the contact's amount plus the full claim fee reserve.
    pub lock_sat: u64,
    /// The hold invoice amount, excluding Lightning routing fees.
    pub debit_sat: u64,
    pub service_fee_sat: u64,
    pub provider_onchain_fee_sat: u64,
    /// Maximum claim fee. Unused reserve returns to the wallet as on-chain change.
    /// Legacy routes without change spend this amount as a fixed fee.
    pub claim_fee_sat: u64,
    /// Maximum quoted cost (`debit_sat - delivered_sat`), before any change returns.
    pub total_fee_sat: u64,
    pub atomicity: String,
    pub valid_until_unix: u64,
    /// How many providers were asked for a quote.
    pub providers_quoted: u32,
}

/// A committed swap: the hold invoice the wallet pays to start it.
#[derive(Debug, Clone, uniffi::Record)]
pub struct PubkySwapRoutePayment {
    pub swap_id: String,
    pub invoice: String,
    pub debit_sat: u64,
    pub delivered_sat: u64,
    pub destination_address: String,
    pub htlc_address: String,
    pub timeout_block_height: u32,
    /// Whether the provider accepts an optional `swap.claimable` grant through
    /// `pubky_swaps_send_wake_capability`. Keep advancing even if no wake arrives.
    pub provider_takes_wake: bool,
}

/// Check the Lightning payment separately for settlement, even when the claim is `Failed`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum PubkySwapRouteState {
    /// Waiting for the hold invoice to be paid.
    AwaitingPayment,
    /// Waiting for the lockup, sufficient confirmations or evidence of a pending spend.
    AwaitingLockup {
        confirmations: u32,
        required: u32,
    },
    /// A claim was accepted or observed. Keep advancing until it reaches the required depth.
    /// A replacement can change the transaction ID.
    ClaimBroadcast {
        txid: String,
    },
    /// A claim reached the required depth. After seed recovery, check its outputs before
    /// treating this as delivery to the original contact.
    Claimed {
        txid: String,
    },
    Failed {
        reason: String,
    },
}

/// A Lightning payment the wallet's node sent, which `pubky_swaps_restore` matches to a listed
/// swap by its hash.
#[derive(Debug, Clone, uniffi::Record)]
pub struct PubkySwapSentPayment {
    pub payment_hash_hex: String,
    /// What the payment paid the provider, routing fees excluded.
    pub amount_sat: u64,
    /// Whether the payment settled, so the provider holds the preimage. A pending payment is
    /// still in flight.
    pub settled: bool,
}

/// What `pubky_swaps_restore` found, by swap id.
#[derive(Debug, Clone, Default, uniffi::Record)]
pub struct PubkySwapRestoreReport {
    /// Swaps rebuilt now; drive each with `pubky_swaps_advance`.
    pub restored: Vec<String>,
    /// Swaps already on record, listed again; drive the unfinished ones with `pubky_swaps_advance`.
    pub known: Vec<String>,
    /// Swaps the provider lists as finished, which get no record.
    pub finished: Vec<String>,
    /// Providers whose list was not read in full; restore again later to finish it.
    pub incomplete_providers: Vec<String>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PubkySwapRouteStatus {
    pub swap_id: String,
    pub state: PubkySwapRouteState,
    pub provider_pubky: String,
    /// The exact quoted payment, or the wallet's expected sweep amount after seed recovery.
    /// A recovery fee bump can reduce the latter.
    pub delivered_sat: u64,
    /// The quoted contact address or, for a rebuilt record, the wallet's recovery address.
    pub destination_address: String,
    /// The hash of the swap's hold invoice, so the app can find its payment, also for a swap
    /// `pubky_swaps_restore` rebuilt. Stop advancing once that payment failed.
    #[uniffi(default = "")]
    pub payment_hash_hex: String,
}
