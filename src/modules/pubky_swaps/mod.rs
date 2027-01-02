//! Pubky Swaps as Paykit routes: when no rail the wallet holds reaches an endpoint a Paykit
//! contact published, route the payment through a Pubky Swaps provider (`swap/1`).
//! See README.md.

mod cap;
mod claim;
mod client;
mod delegation;
mod dispatch;
mod errors;
mod keys;
mod router;
mod store;
mod transport;
mod types;

pub(crate) use client::wipe;
pub use client::{
    advance_swap, commit_route, provider_edges, restore_swaps, route_paykit_payment,
    send_wake_capability,
};
pub(crate) use dispatch::check_kept as dispatch_check_kept;
pub use dispatch::{
    advance as dispatch_advance, check_contract as dispatch_check_contract,
    check_quote as dispatch_check_quote, lockup_sat as dispatch_lockup_sat,
    new_keys as dispatch_new_keys, AdvanceRequest, PubkySwapClaimFacts, PubkySwapDispatchContract,
    PubkySwapDispatchCost, PubkySwapDispatchKeys, PubkySwapDispatchState, PubkySwapPayTo,
};
pub use errors::PubkySwapError;
pub(crate) use store::{check_kept, init, wipe_count};
pub use types::*;
