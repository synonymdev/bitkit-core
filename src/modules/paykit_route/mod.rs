//! Wallet-local route selection for paying a Paykit contact.

mod bitcoin;
#[cfg(test)]
mod differential_tests;
mod endpoints;
mod errors;
mod router;
mod types;

pub(crate) use bitcoin::{atomicity, leg_eta_s, mode, policy, sats};
pub use endpoints::filter_endpoints;
pub(crate) use endpoints::{network_label, LIGHTNING_RAIL};
pub use errors::PaykitRouteError;
pub(crate) use router::onchain_endpoint;
pub use router::route_payment;
pub use types::{
    PaykitAmount, PaykitBalance, PaykitEndpoint, PaykitEndpointFilter, PaykitEndpointSkip,
    PaykitRoute, PaykitRouteMode, PaykitRouteRequest, ServiceRouteLeg, SkippedPaykitEndpoint,
};
