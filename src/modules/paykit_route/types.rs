use serde::{Deserialize, Serialize};

use crate::modules::pubky_swaps::PubkySwapRouteQuote;

/// A Payment Endpoint the contact published: its Payment Endpoint Identifier, such as
/// `btc-lightning-bolt11`, `btc-bitcoin-p2tr` or `usdt-arbitrum-address`, and the value a payer
/// pays to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct PaykitEndpoint {
    pub method_id: String,
    pub value: String,
}

/// An amount of one asset, in the asset's smallest unit: `btc` in sats (8 decimals), `usdt` in
/// millionths (6 decimals, as USDT0 on Arbitrum). An asset whose amounts don't fit `u64` atomic
/// units, such as an 18-decimal token, can't be routed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct PaykitAmount {
    /// The asset segment of the Payment Endpoint Identifiers it pays, such as `btc` or `usdt`.
    pub asset: String,
    /// Decimals of the asset, which must match the router's identifier table.
    pub decimals: u8,
    /// The amount in the asset's smallest unit.
    pub atomic: u64,
}

impl PaykitAmount {
    /// A bitcoin amount in sats.
    pub fn sats(sats: u64) -> Self {
        Self {
            asset: "btc".into(),
            decimals: 8,
            atomic: sats,
        }
    }
}

/// What the wallet can spend on one rail, net of the fees a payment of the request's amount costs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct PaykitBalance {
    /// The rail segment of the Payment Endpoint Identifiers this balance pays: `lightning` (Spark's
    /// balance included), the wallet network's on-chain rail (`bitcoin`, `testnet`, `signet` or
    /// `regtest`) or `arbitrum`.
    pub rail: String,
    pub amount: PaykitAmount,
}

/// What the wallet knows when it pays a Paykit contact: the amount, the endpoints the contact
/// published and what the wallet can spend on each rail.
#[derive(Debug, Clone, uniffi::Record)]
pub struct PaykitRouteRequest {
    pub amount: PaykitAmount,
    /// All of the contact's current Payment Endpoints, as Paykit resolved them. Pass the full list,
    /// endpoints of other assets and unknown identifiers included: the router filters them with
    /// `paykit_route_filter_endpoints` and picks the endpoint, checking BOLT11 invoices for network,
    /// expiry and amount.
    pub contact_endpoints: Vec<PaykitEndpoint>,
    /// What the wallet can spend, at most one balance per asset and rail.
    pub balances: Vec<PaykitBalance>,
    /// Legs through services the wallet holds a balance on, such as a Spark withdrawal to the
    /// contact's on-chain address, each already quoted by the app's engine for that service.
    pub service_legs: Vec<ServiceRouteLeg>,
    /// Candidate Pubky Swaps providers as pubkys, usually the user's contacts. Only
    /// `pubky_swaps_route_paykit_payment` asks them; a contact that runs no provider is skipped.
    pub providers: Vec<String>,
    /// Fee rate for the wallet's own claim transaction on a swap route.
    pub fee_rate_sat_vb: u64,
    /// How the router ranks the routes that reach the contact; none is `Cheapest`. Only a bitcoin
    /// amount is ranked by mode.
    #[uniffi(default = None)]
    pub mode: Option<PaykitRouteMode>,
}

/// The user's route preference, as Paykit's route solver ranks routes. Every mode pays from the
/// wallet's own balance before any service leg.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
pub enum PaykitRouteMode {
    /// Lowest cost first. Since balances are net of fees, Lightning before on chain, then the
    /// service leg that debits least.
    #[default]
    Cheapest,
    /// Fastest first, within 1% of the amount over the cheapest route.
    Fastest,
    /// Least exposure first: no custodian, then fewer on-chain transactions.
    MostPrivate,
}

impl PaykitRouteRequest {
    /// What the wallet can spend of `asset` on `rail`.
    pub(crate) fn spendable(&self, asset: &str, rail: &str) -> u64 {
        self.balances
            .iter()
            .find(|b| b.rail == rail && b.amount.asset == asset)
            .map_or(0, |b| b.amount.atomic)
    }
}

/// A one-leg route through a service the wallet holds a balance on, such as a Spark withdrawal
/// to the contact's on-chain address. The app quotes it and runs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct ServiceRouteLeg {
    /// The service, such as `spark`.
    pub service: String,
    /// The contact endpoint the service delivers to. It must be one the contact published.
    pub endpoint: PaykitEndpoint,
    /// What the contact receives, in the endpoint's asset.
    pub delivered: PaykitAmount,
    /// What the wallet's balance on the service is debited, which may be another asset than
    /// `delivered`.
    pub debit: PaykitAmount,
    /// Who the wallet trusts to complete the leg: `trusted` for Spark's operators.
    pub atomicity: String,
    /// When the quote stops holding, or 0 when it does not expire.
    pub valid_until_unix: u64,
}

/// The route the router picked.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum PaykitRoute {
    /// The wallet can pay this endpoint from its own balance.
    Direct { endpoint: PaykitEndpoint },
    /// A service the wallet holds a balance on delivers to the contact. The app runs the leg.
    Service { leg: ServiceRouteLeg },
    /// The wallet pays over Lightning and a Pubky Swaps provider delivers on-chain.
    Swap { quote: PubkySwapRouteQuote },
    /// Nothing can pay this contact. `reason` is English detail for logs; the app shows its own
    /// localized text.
    None { reason: String },
}

/// The contact's endpoints split into those the router can pay and those it skips, with why.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PaykitEndpointFilter {
    /// Endpoints with a known identifier for the wallet's network and a value, in the contact's
    /// order.
    pub routable: Vec<PaykitEndpoint>,
    pub skipped: Vec<SkippedPaykitEndpoint>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SkippedPaykitEndpoint {
    pub endpoint: PaykitEndpoint,
    pub reason: PaykitEndpointSkip,
}

/// Why the router skips an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PaykitEndpointSkip {
    /// The identifier is not in the router's table, so no rail of this wallet pays it.
    UnknownIdentifier,
    /// An on-chain identifier for another network than the wallet's.
    OtherNetwork,
    /// The endpoint has no value to pay to.
    EmptyValue,
}
