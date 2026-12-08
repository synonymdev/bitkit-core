//! Pubky Swaps as Paykit routes: when no rail the wallet holds reaches an endpoint a Paykit
//! contact published, route the payment through a Pubky Swaps provider (`swap/1`).
//! See README.md.

mod cap;
mod claim;
mod claim_tx;
mod client;
mod delegation;
mod errors;
mod fees;
mod keys;
#[cfg(test)]
mod regtest;
mod router;
mod store;
mod transport;
mod types;

pub use client::{
    advance_swap, commit_route, provider_edges, restore_swaps, route_paykit_payment,
    route_paykit_payment_with_change, send_wake_capability,
};
pub use errors::PubkySwapError;
pub(crate) use store::init;
pub use types::*;
