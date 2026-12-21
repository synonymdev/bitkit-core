//! The Paykit Router and the rules bitcoin was routed by before it, side by side on the same
//! requests. Every request the fixtures build is routed both ways; the routes must match, or differ
//! in one of the ways `explained` names, and then the rules must agree once the item the Paykit
//! Router refuses is removed.

use lightning_invoice::Currency;

use super::router::route_by_rules;
use super::router::tests::{address, bolt11, NOW};
use super::{
    route_payment, PaykitAmount, PaykitBalance, PaykitEndpoint, PaykitRoute, PaykitRouteMode,
    PaykitRouteRequest, ServiceRouteLeg,
};

const NOW_MS: u64 = NOW * 1_000;
const AMOUNT: u64 = 20_000;
/// A value no on-chain address parses as.
const MALFORMED: &str = "not-an-address";

fn ep(method_id: &str, value: String) -> PaykitEndpoint {
    PaykitEndpoint {
        method_id: method_id.into(),
        value,
    }
}

/// Endpoints a contact may publish: a payable and an expired invoice, an LNURL, each regtest
/// address type, an address for another network and a malformed one.
fn pool() -> Vec<PaykitEndpoint> {
    let msat = Some(AMOUNT * 1_000);
    vec![
        ep(
            "btc-lightning-bolt11",
            bolt11(Currency::Regtest, msat, 3_600),
        ),
        ep("btc-lightning-bolt11", bolt11(Currency::Regtest, msat, 5)),
        ep("btc-lightning-lnurl", "lnurl1dp68gurn8ghj7".into()),
        ep("btc-regtest-p2tr", address("btc-regtest-p2tr", 0xcd)),
        ep("btc-regtest-p2wpkh", address("btc-regtest-p2wpkh", 0xcd)),
        ep("btc-regtest-p2sh", address("btc-regtest-p2sh", 0xcd)),
        ep("btc-regtest-p2pkh", address("btc-regtest-p2pkh", 0xcd)),
        ep("btc-bitcoin-p2tr", address("btc-bitcoin-p2tr", 0xcd)),
        ep("btc-regtest-p2tr", MALFORMED.into()),
    ]
}

fn leg(
    service: &str,
    endpoint: &PaykitEndpoint,
    delivered: u64,
    debit: u64,
    until: u64,
) -> ServiceRouteLeg {
    ServiceRouteLeg {
        service: service.into(),
        endpoint: endpoint.clone(),
        delivered: PaykitAmount::sats(delivered),
        debit: PaykitAmount::sats(debit),
        atomicity: "trusted".into(),
        valid_until_unix: until,
    }
}

/// Sets of quoted legs to the pool's on-chain endpoints: live ones, a cheaper one that expires
/// within 5 s, one short of the amount, one to an unpublished address, ties between atomicities
/// and between services, and one to the malformed address.
fn leg_sets(pool: &[PaykitEndpoint]) -> Vec<Vec<ServiceRouteLeg>> {
    let (p2tr, p2wpkh, malformed) = (&pool[3], &pool[4], &pool[8]);
    let unpublished = ep("btc-regtest-p2wpkh", address("btc-regtest-p2wpkh", 0xef));
    vec![
        vec![],
        vec![
            leg("spark", p2wpkh, AMOUNT, 20_300, 0),
            leg("spark", p2tr, AMOUNT, 20_200, NOW + 60),
            leg("spark", p2wpkh, AMOUNT, 20_100, NOW + 3),
            leg("spark", p2wpkh, AMOUNT - 1, 19_000, 0),
            leg("spark", &unpublished, AMOUNT, 20_001, 0),
        ],
        vec![
            leg("spark", p2tr, AMOUNT, 20_100, 0),
            ServiceRouteLeg {
                atomicity: "hash".into(),
                ..leg("spark", p2wpkh, AMOUNT, 20_100, 0)
            },
        ],
        vec![
            leg("spark", p2wpkh, AMOUNT, 20_100, 0),
            leg("other", p2tr, AMOUNT, 20_100, 0),
        ],
        vec![
            leg("spark", malformed, AMOUNT, 20_050, 0),
            leg("spark", p2wpkh, AMOUNT, 20_400, NOW + 5),
        ],
    ]
}

fn request(
    endpoints: Vec<PaykitEndpoint>,
    lightning: u64,
    onchain: u64,
    legs: Vec<ServiceRouteLeg>,
) -> PaykitRouteRequest {
    PaykitRouteRequest {
        amount: PaykitAmount::sats(AMOUNT),
        contact_endpoints: endpoints,
        balances: vec![
            PaykitBalance {
                rail: "lightning".into(),
                amount: PaykitAmount::sats(lightning),
            },
            PaykitBalance {
                rail: "regtest".into(),
                amount: PaykitAmount::sats(onchain),
            },
        ],
        service_legs: legs,
        providers: vec![],
        fee_rate_sat_vb: 2,
        mode: None,
    }
}

/// The request without what the Paykit Router refuses in the rules' route, when the routes differ
/// in a way the Paykit Router means to: the request to route by the rules again.
fn explained(
    request: &PaykitRouteRequest,
    old: &PaykitRoute,
    new: &PaykitRoute,
) -> Option<PaykitRouteRequest> {
    let mut fixed = request.clone();
    match old {
        // The Paykit Router pays only an address that parses for the network and type its
        // identifier names; the rules only checked for a value.
        PaykitRoute::Direct { endpoint } if endpoint.value == MALFORMED => {
            fixed.contact_endpoints.retain(|e| e != endpoint);
        }
        PaykitRoute::Service { leg } if leg.endpoint.value == MALFORMED => {
            fixed.service_legs.retain(|l| l != leg);
        }
        // The Paykit Router uses a quote only while it holds 5 s past now (Gate 8); the rules took
        // any quote not yet expired.
        PaykitRoute::Service { leg }
            if leg.valid_until_unix != 0 && leg.valid_until_unix < NOW + 5 =>
        {
            fixed.service_legs.retain(|l| l != leg);
        }
        // Legs that debit the same: the Paykit Router takes the stronger atomicity, then the lower
        // route ID, which starts with the service, where the rules kept the first in the request.
        PaykitRoute::Service { leg } => {
            let PaykitRoute::Service { leg: picked } = new else {
                return None;
            };
            let tie = picked.debit == leg.debit
                && (picked.service != leg.service || picked.atomicity != leg.atomicity);
            return tie.then(|| {
                fixed.service_legs.retain(|l| l == picked);
                fixed
            });
        }
        _ => return None,
    }
    Some(fixed)
}

/// Routes `request` both ways on `network` and fails, naming the request, on an unexplained
/// difference. Returns whether the routes differed.
fn compare(request: &PaykitRouteRequest, network: bitcoin::Network) -> bool {
    let new = route_payment(request, network, NOW_MS).unwrap();
    let mut current = request.clone();
    let mut old = route_by_rules(&current, network, NOW);
    let differed = old != new;
    // A difference can hide another: the malformed address before an expiring quote.
    for _ in 0..4 {
        if old == new {
            return differed;
        }
        let Some(fixed) = explained(&current, &old, &new) else {
            break;
        };
        current = fixed;
        old = route_by_rules(&current, network, NOW);
    }
    panic!("paykit router {new:?}\nrules {old:?}\nfor {request:#?}");
}

#[test]
fn paykit_router_matches_the_rules_or_says_why() {
    let pool = pool();
    let legs = leg_sets(&pool);
    let (mut runs, mut differed) = (0, 0);
    for mask in 0u32..(1 << pool.len()) {
        let endpoints: Vec<_> = (0..pool.len())
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| pool[i].clone())
            .collect();
        for lightning in [AMOUNT - 1, AMOUNT] {
            for onchain in [0, AMOUNT] {
                for legs in &legs {
                    let request = request(endpoints.clone(), lightning, onchain, legs.clone());
                    differed += usize::from(compare(&request, bitcoin::Network::Regtest));
                    runs += 1;
                }
            }
        }
    }
    // Testnet4 has no rail: neither way pays any of these endpoints there.
    for legs in &legs {
        compare(
            &request(pool.clone(), AMOUNT, AMOUNT, legs.clone()),
            bitcoin::Network::Testnet4,
        );
    }
    assert_eq!(runs, 10_240);
    assert!(
        differed > 0,
        "the fixtures no longer reach an explained difference"
    );
}

#[test]
fn every_mode_pays_lightning_before_on_chain_and_directly_before_a_leg() {
    let pool = pool();
    let legs = vec![leg("spark", &pool[4], AMOUNT, AMOUNT, 0)];
    for mode in [
        None,
        Some(PaykitRouteMode::Cheapest),
        Some(PaykitRouteMode::Fastest),
        Some(PaykitRouteMode::MostPrivate),
    ] {
        let mut both = request(
            vec![pool[4].clone(), pool[0].clone()],
            AMOUNT,
            AMOUNT,
            legs.clone(),
        );
        both.mode = mode;
        let route =
            |r: &PaykitRouteRequest| route_payment(r, bitcoin::Network::Regtest, NOW_MS).unwrap();
        assert_eq!(
            route(&both),
            PaykitRoute::Direct {
                endpoint: pool[0].clone()
            },
            "{mode:?}"
        );
        both.balances[0].amount.atomic = 0;
        assert_eq!(
            route(&both),
            PaykitRoute::Direct {
                endpoint: pool[4].clone()
            },
            "{mode:?}"
        );
        both.balances[1].amount.atomic = 0;
        assert_eq!(
            route(&both),
            PaykitRoute::Service {
                leg: legs[0].clone()
            },
            "{mode:?}"
        );
    }
}

#[test]
fn modes_rank_legs_by_their_atomicity() {
    let pool = pool();
    let trusted = leg("spark", &pool[4], AMOUNT, 20_100, 0);
    let hash = ServiceRouteLeg {
        atomicity: "hash".into(),
        ..leg("swapper", &pool[3], AMOUNT, 20_150, 0)
    };
    let mut both = request(pool.clone(), 0, 0, vec![trusted.clone(), hash.clone()]);
    let route =
        |r: &PaykitRouteRequest| route_payment(r, bitcoin::Network::Regtest, NOW_MS).unwrap();
    for (mode, picked) in [
        (None, &trusted),
        (Some(PaykitRouteMode::Fastest), &trusted),
        (Some(PaykitRouteMode::MostPrivate), &hash),
    ] {
        both.mode = mode;
        assert_eq!(
            route(&both),
            PaykitRoute::Service {
                leg: picked.clone()
            },
            "{mode:?}"
        );
    }
    // A spelling the Paykit Router doesn't know makes a leg ineligible, even when it debits less.
    let unknown = ServiceRouteLeg {
        atomicity: "pinky-promise".into(),
        ..leg("aaa", &pool[3], AMOUNT, 20_050, 0)
    };
    both.mode = None;
    both.service_legs = vec![unknown.clone(), trusted.clone()];
    assert_eq!(route(&both), PaykitRoute::Service { leg: trusted });
    both.service_legs = vec![unknown];
    assert!(!matches!(route(&both), PaykitRoute::Service { .. }));
}

#[test]
fn leaves_out_bitcoin_legs_debiting_another_asset_and_refuses_unpayable_amounts() {
    // The Paykit Router compares sats debits only; the rules paid the leg that debits the least
    // USDT.
    let pool = pool();
    let mut usdt = leg("orchestra", &pool[4], AMOUNT, 0, 0);
    usdt.debit = PaykitAmount {
        asset: "usdt".into(),
        decimals: 6,
        atomic: 30_000_000,
    };
    let request = request(pool.clone(), 0, 0, vec![usdt.clone()]);
    assert_eq!(
        route_by_rules(&request, bitcoin::Network::Regtest, NOW),
        PaykitRoute::Service { leg: usdt }
    );
    assert!(matches!(
        route_payment(&request, bitcoin::Network::Regtest, NOW_MS).unwrap(),
        PaykitRoute::None { .. }
    ));
    // An amount the Paykit Router can't hold in millisatoshis.
    let mut huge = request;
    huge.amount = PaykitAmount::sats(u64::MAX / 1_000 + 1);
    assert!(route_payment(&huge, bitcoin::Network::Regtest, NOW_MS).is_err());
}
