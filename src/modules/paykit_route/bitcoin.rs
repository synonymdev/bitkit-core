//! Routes a bitcoin amount with the Paykit Router (`paykit-router`): the request's endpoints,
//! balances and service legs become the Paykit Router's Bitcoin request, and the route it ranks
//! first maps back to the contact's endpoint or the app's leg, unchanged.

use paykit_lib::{
    Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
};
use paykit_router::bitcoin::{
    self as paykit, DirectBalance, Endpoint, Route, ServiceLeg, BITCOIN_CONFIRMATION_S,
};
use paykit_router::{Atomicity, Mode, Policy, TrustPolicy};

use super::endpoints::{classify, network_label, LIGHTNING_RAIL};
use super::errors::PaykitRouteError;
use super::types::{PaykitEndpoint, PaykitRoute, PaykitRouteMode, PaykitRouteRequest};

/// Expected seconds for a Lightning payment to settle, the Paykit Router's `instant` bucket.
const LIGHTNING_ETA_S: u64 = 5;

/// The Paykit Router's mode for the app's; none is `cheapest`.
pub(crate) fn mode(mode: Option<PaykitRouteMode>) -> Mode {
    match mode.unwrap_or_default() {
        PaykitRouteMode::Cheapest => Mode::Cheapest,
        PaykitRouteMode::Fastest => Mode::Fastest,
        PaykitRouteMode::MostPrivate => Mode::MostPrivate,
    }
}

/// The Paykit Router's endpoint for a contact endpoint, or `None` when Paykit's identifier or
/// payload rules refuse it. Every endpoint is reusable and has no App ID: the contact's endpoints
/// are its public ones, and the apps don't pass the App ID that published them. Built the same way
/// for a leg's endpoint, so the Paykit Router's check that the contact published it compares like
/// with like.
fn endpoint(method_id: &str, value: &str) -> Option<Endpoint> {
    Some(Endpoint {
        identifier: PaymentEndpointIdentifier::new(method_id).ok()?,
        payload: PaymentEndpointPayload::new(value).ok()?,
        reusable: true,
        app_id: String::new(),
    })
}

/// `sat` satoshis as a `btc` amount, for the Paykit Router's spends.
pub(crate) fn sats(sat: u64) -> Option<PaymentAmount> {
    Some(PaymentAmount {
        // 10^10 units of 10^-18 BTC per satoshi; `u64::MAX` sats times that fits a `u128`.
        value: Decimal::from_scaled(u128::from(sat) * 10_000_000_000),
        asset: Asset::new("btc").ok()?,
    })
}

/// Whether the Paykit Router would pay `endpoint` on chain on `network`.
pub(super) fn onchain_payable(endpoint: &PaykitEndpoint, network: bitcoin::Network) -> bool {
    self::endpoint(&endpoint.method_id, &endpoint.value)
        .is_some_and(|e| paykit::onchain_payable(&e, network))
}

/// A balance net of fees, so the Paykit Router adds none: two direct routes cost the amount alike,
/// and the Paykit Router prefers Lightning, which publishes no transaction, as the old router did.
fn balance(spendable_sat: u64, eta_s: u64) -> DirectBalance {
    DirectBalance {
        spendable_msat: spendable_sat.saturating_mul(1_000),
        fee_msat: 0,
        eta_s: Some(eta_s),
    }
}

/// The Paykit Router's thresholds for the wallet: its defaults, with every direct route ranked
/// before every routed one, so the wallet pays from its own balance whenever it can and asks no
/// provider then (router-modes Section 3 item 5).
pub(crate) fn policy() -> Policy {
    Policy {
        direct_first: true,
        ..Policy::default()
    }
}

/// The Paykit Router's class for a leg's `atomicity`, or `None` when Gate 3 refuses the leg: a
/// spelling the Paykit Router doesn't know (Gate 3 fails closed), `direct`, which no routed leg can
/// be, or a class weaker than the wallet's default floor. The apps send `trusted` for Spark's
/// operators, which is `operator`.
pub(crate) fn atomicity(text: &str) -> Option<Atomicity> {
    match text {
        "trusted" => Some(Atomicity::Operator),
        other => Atomicity::parse(other),
    }
    .filter(|a| *a != Atomicity::Direct && *a <= TrustPolicy::default().atomicity_min)
}

/// Expected seconds for a service leg to deliver to `endpoint` on `network`: a Lightning payment
/// settles at once, an on-chain one after a confirmation; `None` for another asset.
pub(crate) fn leg_eta_s(endpoint: &PaykitEndpoint, network: bitcoin::Network) -> Option<u64> {
    let id = classify(endpoint, network).ok()?;
    (id.asset == "btc").then_some(if id.rail == LIGHTNING_RAIL {
        LIGHTNING_ETA_S
    } else {
        BITCOIN_CONFIRMATION_S
    })
}

/// Route a bitcoin `request` at `now_ms` with the Paykit Router in the request's mode. The request
/// must have passed the router's validation. Legs that debit another asset than bitcoin are left
/// out: the Paykit Router compares bitcoin debits only.
pub(super) fn route_bitcoin(
    request: &PaykitRouteRequest,
    network: bitcoin::Network,
    now_ms: u64,
) -> Result<PaykitRoute, PaykitRouteError> {
    let amount_msat = request.amount.atomic.checked_mul(1_000).ok_or_else(|| {
        PaykitRouteError::InvalidRequest {
            error_details: "amount too large".into(),
        }
    })?;
    // The contact endpoints the Paykit Router may pay, each with its index in the request.
    let endpoints: Vec<(usize, Endpoint)> = request
        .contact_endpoints
        .iter()
        .enumerate()
        .filter(|(_, e)| classify(e, network).is_ok_and(|id| id.asset == "btc"))
        .filter_map(|(i, e)| endpoint(&e.method_id, &e.value).map(|ep| (i, ep)))
        .collect();
    // Each leg's offer is its index in the request, zero-padded, so legs of one service to one
    // endpoint get their own route IDs and equal debits keep the request's order.
    let service_legs = request
        .service_legs
        .iter()
        .enumerate()
        .filter(|(_, leg)| leg.delivered.asset == "btc" && leg.debit.asset == "btc")
        .filter_map(|(i, leg)| {
            Some(ServiceLeg {
                service: leg.service.clone(),
                offer: format!("{i:010}"),
                endpoint: endpoint(&leg.endpoint.method_id, &leg.endpoint.value)?,
                delivered_sat: leg.delivered.atomic,
                debit_sat: leg.debit.atomic,
                atomicity: atomicity(&leg.atomicity)?,
                custodial: true,
                valid_until_unix: (leg.valid_until_unix != 0).then_some(leg.valid_until_unix),
                eta_s: leg_eta_s(&leg.endpoint, network),
                new_party: false,
                trust_labels: vec![],
                via: vec![],
            })
        })
        .collect();
    let paykit_request = paykit::Request {
        amount_msat,
        endpoints: endpoints.iter().map(|(_, e)| e.clone()).collect(),
        lightning: Some(balance(
            request.spendable("btc", LIGHTNING_RAIL),
            LIGHTNING_ETA_S,
        )),
        onchain: network_label(network)
            .map(|rail| balance(request.spendable("btc", rail), BITCOIN_CONFIRMATION_S)),
        service_legs,
        deadline_ms: None,
        excluded_routes: vec![],
        trust: TrustPolicy::default(),
    };
    let route = paykit::route_payment(
        &paykit_request,
        mode(request.mode),
        &policy(),
        network,
        now_ms,
    )
    .map_err(|e| PaykitRouteError::InvalidRequest {
        error_details: e.to_string(),
    })?;
    Ok(match route {
        Route::Direct { endpoint, .. } => {
            let index = endpoints
                .iter()
                .find(|(_, e)| *e == endpoint)
                .map(|(i, _)| *i);
            match index {
                Some(i) => PaykitRoute::Direct {
                    endpoint: request.contact_endpoints[i].clone(),
                },
                None => no_route(),
            }
        }
        Route::Service { leg, .. } => match leg.offer.parse::<usize>() {
            Ok(i) if i < request.service_legs.len() => PaykitRoute::Service {
                leg: request.service_legs[i].clone(),
            },
            _ => no_route(),
        },
        Route::None { .. } => no_route(),
    })
}

/// The router's answer when nothing reaches the contact.
pub(super) fn no_route() -> PaykitRoute {
    PaykitRoute::None {
        reason: "No balance can reach an endpoint this contact accepts.".into(),
    }
}
