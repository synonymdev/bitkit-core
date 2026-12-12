//! Wallet-local route selection for paying a Paykit contact.

#[cfg(test)]
mod differential_tests;
mod endpoints;
mod errors;
mod router;
mod solver;
mod types;

pub use endpoints::filter_endpoints;
pub(crate) use endpoints::{network_label, LIGHTNING_RAIL};
pub use errors::PaykitRouteError;
pub(crate) use router::onchain_endpoint;
pub use router::route_payment;
pub(crate) use solver::{atomicity, leg_eta_s, mode, policy, sats};
pub use types::{
    PaykitAmount, PaykitBalance, PaykitEndpoint, PaykitEndpointFilter, PaykitEndpointSkip,
    PaykitRoute, PaykitRouteMode, PaykitRouteRequest, ServiceRouteLeg, SkippedPaykitEndpoint,
};
