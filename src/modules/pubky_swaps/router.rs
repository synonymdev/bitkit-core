//! Wallet-local route selection for a Paykit payment (Paykit Capabilities §9.1, one `swap/1`
//! leg at most).
//!
//! A contact the wallet can pay from its own balance is paid directly. Otherwise the router
//! turns each trusted provider's offer into `swap/1` edges, keeps the edges that connect a rail
//! the wallet holds to an endpoint the contact published, pre-ranks them by indicative fee,
//! asks the best few for a firm quote, and picks the one that debits the wallet least for the
//! exact amount the contact must receive.

use swap_common::messages::SwapOffer;
use swap_common::SwapDirection;

use paykit_lib::PaymentAmount;
use paykit_solver::{rank, Atomicity, Candidate, Group};

use crate::modules::paykit_route::{self, network_label, sats, PaykitRouteMode};

use super::types::{PaykitRoute, PubkySwapRouteQuote, ServiceRouteLeg, SwapRouteEdge};

pub(crate) const LIGHTNING_BOLT11: &str = "btc-lightning-bolt11";
/// Providers asked for a firm quote per payment (§9.1 `fanout_budget`).
pub(crate) const FANOUT_BUDGET: usize = 3;

/// On-chain address types in the order Bitkit prefers to pay them.
const ONCHAIN_PREFERENCE: [&str; 4] = ["p2tr", "p2wpkh", "p2sh", "p2pkh"];

/// The `swap/1` edges an offer advertises (Paykit Capabilities §13.1), one per on-chain Payment
/// Endpoint Identifier the provider pays or accepts. The fee, minimum and `fund_within_secs` are
/// offer-wide, so every edge carries the same numbers.
pub(crate) fn edges_from_offer(offer: &SwapOffer) -> Vec<SwapRouteEdge> {
    let Some(network) = network_label(offer.network.to_bitcoin_network()) else {
        return vec![];
    };
    let mut edges = vec![];
    for direction in &offer.directions {
        for kind in ONCHAIN_PREFERENCE {
            let onchain = format!("btc-{network}-{kind}");
            let (dir, from, to) = match direction {
                SwapDirection::Reverse => ("reverse", LIGHTNING_BOLT11.to_string(), onchain),
                SwapDirection::Submarine => ("submarine", onchain, LIGHTNING_BOLT11.to_string()),
            };
            edges.push(SwapRouteEdge {
                provider_pubky: offer.provider_pkarr.clone(),
                offer_id: offer.offer_id.to_string(),
                direction: dir.to_string(),
                from_endpoint: from,
                to_endpoint: to,
                min_sat: offer.effective_min_amount_sat(),
                max_sat: offer.max_amount_sat,
                base_fee_sat: offer.base_fee_sat,
                fee_ppm: offer.fee_ppm,
                onchain_fee_sat: offer.onchain_fee_sat,
                atomicity: "hash".to_string(),
                fund_within_secs: offer.fund_within_secs,
            });
        }
    }
    edges
}

/// Indicative fee of an edge for `amount_sat`: base + ppm + on-chain (§6.2).
pub(crate) fn indicative_fee(edge: &SwapRouteEdge, amount_sat: u64) -> u64 {
    let proportional = (u128::from(amount_sat) * u128::from(edge.fee_ppm) / 1_000_000) as u64;
    edge.base_fee_sat
        .saturating_add(proportional)
        .saturating_add(edge.onchain_fee_sat)
}

/// Reverse edges that deliver to `endpoint`, can lock `lock_sat`, stay within the client's fee
/// cap (swap-common refuses a quote above it) and that the wallet can afford over Lightning,
/// cheapest first, at most [`FANOUT_BUDGET`]. In `fastest` they go in the solver's order instead,
/// by `eta_s` within its premium over the cheapest for delivering `mode`'s amount, so a quicker
/// provider is asked too, and the cheapest keeps the last place when it would miss the budget.
pub(crate) fn rank_reverse_edges(
    edges: Vec<SwapRouteEdge>,
    endpoint: &str,
    lock_sat: u64,
    lightning_spendable_sat: u64,
    max_fee_bps: u16,
    mode: Option<(PaykitRouteMode, u64)>,
    eta_s: impl Fn(&SwapRouteEdge) -> Option<u64>,
) -> Vec<SwapRouteEdge> {
    let max_fee = (u128::from(lock_sat) * u128::from(max_fee_bps) / 10_000) as u64;
    let mut usable: Vec<_> = edges
        .into_iter()
        .filter(|e| e.direction == "reverse" && e.to_endpoint == endpoint)
        .filter(|e| lock_sat >= e.min_sat && lock_sat <= e.max_sat)
        .filter(|e| indicative_fee(e, lock_sat) <= max_fee)
        .filter(|e| lock_sat.saturating_add(indicative_fee(e, lock_sat)) <= lightning_spendable_sat)
        .collect();
    usable.sort_by_key(|e| indicative_fee(e, lock_sat));
    let cheapest = usable.first().cloned();
    if let Some((PaykitRouteMode::Fastest, delivered_sat)) = mode {
        usable = fastest_first(usable, lock_sat, delivered_sat, eta_s);
    }
    usable.truncate(FANOUT_BUDGET);
    // The cheapest is always asked, so quicker quotes are still compared with its firm price.
    if let Some(cheapest) = cheapest.filter(|c| !usable.contains(c)) {
        usable.pop();
        usable.push(cheapest);
    }
    usable
}

/// `edges` in the order the solver ranks them in `fastest` for delivering `delivered_sat`, by
/// indicative debit and `eta_s`; as given when it can't rank them.
fn fastest_first(
    edges: Vec<SwapRouteEdge>,
    lock_sat: u64,
    delivered_sat: u64,
    eta_s: impl Fn(&SwapRouteEdge) -> Option<u64>,
) -> Vec<SwapRouteEdge> {
    let candidates: Option<Vec<_>> = edges
        .iter()
        .enumerate()
        .map(|(i, e)| {
            Some(Candidate {
                route_id: format!("{i:010}"),
                group: Group::Routed,
                spend: vec![sats(lock_sat.saturating_add(indicative_fee(e, lock_sat)))?],
                eta_s: eta_s(e),
                atomicity: Atomicity::Hash,
                custodial: false,
                new_party: false,
                onchain_txs: 2,
                reusable_endpoint: true,
                trust_labels: vec![],
                via: vec![],
            })
        })
        .collect();
    let order: Option<Vec<usize>> = candidates
        .and_then(|c| {
            rank(
                paykit_route::mode(Some(PaykitRouteMode::Fastest)),
                &sats(delivered_sat)?,
                &[],
                &paykit_route::policy(),
                c,
            )
            .ok()
        })
        .and_then(|ranked| ranked.iter().map(|c| c.route_id.parse().ok()).collect());
    let Some(order) = order else {
        return edges;
    };
    let mut edges: Vec<Option<SwapRouteEdge>> = edges.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|i| edges.get_mut(i)?.take())
        .collect()
}

/// The best of a service leg and swap quotes that deliver the same amount, each with its
/// expected seconds, ranked together as Paykit's route solver ranks them in `mode` (cheapest when
/// none). In `cheapest` the one that debits least wins, and a hash-locked swap wins a tie with a
/// leg, since the wallet trusts no one to complete it; so does a swap against a leg debiting
/// another asset than bitcoin, which no rate prices. In `most_private` a swap beats a custodial
/// leg. In `fastest` the quickest wins within the solver's premium over the cheapest: a leg's
/// `eta_s` follows its endpoint's rail. A leg whose `atomicity` the solver doesn't know is
/// ineligible.
pub(crate) fn cheaper_route(
    service: Option<ServiceRouteLeg>,
    swaps: Vec<(PubkySwapRouteQuote, u64)>,
    mode: Option<PaykitRouteMode>,
    network: bitcoin::Network,
) -> Option<PaykitRoute> {
    let service = service.filter(|leg| paykit_route::atomicity(&leg.atomicity).is_some());
    let Some(delivered_sat) = swaps.first().map(|(quote, _)| quote.delivered_sat) else {
        return service.map(|leg| PaykitRoute::Service { leg });
    };
    let mut candidates = vec![];
    if let Some(leg) = &service {
        let leg_spend = (leg.debit.asset == "btc" && leg.delivered.asset == "btc")
            .then(|| sats(leg.debit.atomic))
            .flatten()
            .into_iter()
            .collect();
        candidates.push(leg_candidate(
            "service".into(),
            leg,
            leg_spend,
            paykit_route::leg_eta_s(&leg.endpoint, network),
        )?);
    }
    for (i, (quote, eta_s)) in swaps.iter().enumerate() {
        // Zero-padded, so equal quotes keep the order they were asked in.
        candidates.push(swap_candidate(
            format!("swap-{i:010}"),
            vec![sats(quote.debit_sat)?],
            Some(*eta_s),
        ));
    }
    let first = rank(
        paykit_route::mode(mode),
        &sats(delivered_sat)?,
        &[],
        &paykit_route::policy(),
        candidates,
    )
    .ok()?
    .into_iter()
    .next()?;
    Some(match first.route_id.strip_prefix("swap-") {
        Some(i) => PaykitRoute::Swap {
            quote: swaps.into_iter().nth(i.parse().ok()?)?.0,
        },
        None => PaykitRoute::Service { leg: service? },
    })
}

/// Whether `service`, the leg in hand, ends `most_private`'s search before any swap provider is
/// asked (solver-modes Section 4.3 item 2): the solver ranks it no worse than a swap on the
/// privacy facts and then atomicity, the keys before cost, so a quote request would only tell
/// one more provider about the payment. Every swap has the same facts, known before it is quoted.
/// Never in the other modes, where a swap may still cost less or settle sooner.
pub(crate) fn ends_swap_discovery(
    service: Option<&ServiceRouteLeg>,
    mode: Option<PaykitRouteMode>,
    delivered_sat: u64,
) -> bool {
    if mode != Some(PaykitRouteMode::MostPrivate) {
        return false;
    }
    let Some(leg) = service else {
        return false;
    };
    // Equal spends and times leave the keys before cost to decide, and the leg's route ID sorts
    // first, so it ranks first when it ties a swap on them.
    let first = (|| {
        let spend = vec![sats(delivered_sat)?];
        let candidates = vec![
            leg_candidate("0-service".into(), leg, spend.clone(), None)?,
            swap_candidate("1-swap".into(), spend, None),
        ];
        rank(
            paykit_route::mode(mode),
            &sats(delivered_sat)?,
            &[],
            &paykit_route::policy(),
            candidates,
        )
        .ok()?
        .into_iter()
        .next()
    })();
    first.is_some_and(|c| c.route_id == "0-service")
}

/// The solver's candidate for a service leg, or `None` when Gate 3 refuses its atomicity. A leg
/// is custodial unless its atomicity says otherwise, and publishes one transaction at most.
fn leg_candidate(
    route_id: String,
    leg: &ServiceRouteLeg,
    spend: Vec<PaymentAmount>,
    eta_s: Option<u64>,
) -> Option<Candidate> {
    Some(routed_candidate(
        route_id,
        spend,
        eta_s,
        paykit_route::atomicity(&leg.atomicity)?,
        true,
        1,
    ))
}

/// The solver's candidate for a Pubky Swaps quote: hash-locked, and the provider's lockup and the
/// wallet's claim are its on-chain transactions.
fn swap_candidate(route_id: String, spend: Vec<PaymentAmount>, eta_s: Option<u64>) -> Candidate {
    routed_candidate(route_id, spend, eta_s, Atomicity::Hash, false, 2)
}

fn routed_candidate(
    route_id: String,
    spend: Vec<PaymentAmount>,
    eta_s: Option<u64>,
    atomicity: Atomicity,
    custodial: bool,
    onchain_txs: u32,
) -> Candidate {
    Candidate {
        route_id,
        group: Group::Routed,
        spend,
        eta_s,
        atomicity,
        custodial,
        new_party: false,
        onchain_txs,
        reusable_endpoint: true,
        trust_labels: vec![],
        via: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::paykit_route::{PaykitAmount, PaykitEndpoint};

    const REGTEST: bitcoin::Network = bitcoin::Network::Regtest;

    fn edge(provider: &str, direction: &str, base: u64, min: u64, max: u64) -> SwapRouteEdge {
        SwapRouteEdge {
            provider_pubky: provider.into(),
            offer_id: "o".into(),
            direction: direction.into(),
            from_endpoint: LIGHTNING_BOLT11.into(),
            to_endpoint: "btc-regtest-p2wpkh".into(),
            min_sat: min,
            max_sat: max,
            base_fee_sat: base,
            fee_ppm: 2500,
            onchain_fee_sat: 500,
            atomicity: "hash".into(),
            fund_within_secs: 300,
        }
    }

    fn endpoint(method_id: &str) -> PaykitEndpoint {
        PaykitEndpoint {
            method_id: method_id.into(),
            value: "v".into(),
        }
    }

    #[test]
    fn ranks_reverse_edges_by_fee_within_bounds_and_budget() {
        let edges = vec![
            edge("expensive", "reverse", 900, 10_000, 1_000_000),
            edge("cheap", "reverse", 100, 10_000, 1_000_000),
            edge("submarine", "submarine", 0, 10_000, 1_000_000),
            edge("too-small", "reverse", 0, 10_000, 15_000),
            edge("min-too-high", "reverse", 0, 50_000, 1_000_000),
        ];
        let ranked = rank_reverse_edges(
            edges,
            "btc-regtest-p2wpkh",
            20_000,
            1_000_000,
            10_000,
            None,
            |_| None,
        );
        let names: Vec<_> = ranked.iter().map(|e| e.provider_pubky.as_str()).collect();
        assert_eq!(names, ["cheap", "expensive"]);
    }

    #[test]
    fn fastest_always_asks_the_cheapest_provider() {
        // A slow cheapest provider and three quick ones within 1% of 20,000.
        let edges: Vec<_> = [("cheap", 100), ("q1", 200), ("q2", 210), ("q3", 220)]
            .into_iter()
            .map(|(p, base)| edge(p, "reverse", base, 0, u64::MAX))
            .collect();
        let eta_s = |e: &SwapRouteEdge| {
            Some(if e.provider_pubky == "cheap" {
                7_800
            } else {
                1_200
            })
        };
        let providers: Vec<_> = rank_reverse_edges(
            edges,
            "btc-regtest-p2wpkh",
            20_000,
            1_000_000,
            500,
            Some((PaykitRouteMode::Fastest, 20_000)),
            eta_s,
        )
        .into_iter()
        .map(|e| e.provider_pubky)
        .collect();
        assert_eq!(providers, ["q1", "q2", "cheap"]);
    }

    #[test]
    fn fastest_asks_a_quicker_provider_beyond_the_three_cheapest() {
        // Three slow providers and a quick one 150 sats dearer, within 1% of 20,000.
        let edges: Vec<_> = [("a", 100), ("b", 101), ("c", 102), ("quick", 250)]
            .into_iter()
            .map(|(p, base)| edge(p, "reverse", base, 0, u64::MAX))
            .collect();
        let eta_s = |e: &SwapRouteEdge| {
            Some(if e.provider_pubky == "quick" {
                1_200
            } else {
                7_800
            })
        };
        let providers = |mode| -> Vec<String> {
            rank_reverse_edges(
                edges.clone(),
                "btc-regtest-p2wpkh",
                20_000,
                1_000_000,
                500,
                mode,
                eta_s,
            )
            .into_iter()
            .map(|e| e.provider_pubky)
            .collect()
        };
        assert_eq!(providers(None), ["a", "b", "c"]);
        assert_eq!(
            providers(Some((PaykitRouteMode::Fastest, 20_000))),
            ["quick", "a", "b"]
        );
    }

    #[test]
    fn drops_edges_the_wallet_cannot_afford() {
        let edges = vec![edge("p", "reverse", 100, 10_000, 1_000_000)];
        // 20,000 locked + 100 + 50 + 500 fee = 20,650.
        let rank = |spendable| {
            rank_reverse_edges(
                edges.clone(),
                "btc-regtest-p2wpkh",
                20_000,
                spendable,
                500,
                None,
                |_| None,
            )
        };
        assert!(rank(20_649).is_empty());
        assert_eq!(rank(20_650).len(), 1);
    }

    #[test]
    fn indicative_fee_matches_the_offer_formula() {
        let e = edge("p", "reverse", 100, 0, u64::MAX);
        assert_eq!(indicative_fee(&e, 100_000), 100 + 250 + 500);
    }

    fn leg(
        service: &str,
        method_id: &str,
        delivered: u64,
        debit: u64,
        until: u64,
    ) -> ServiceRouteLeg {
        ServiceRouteLeg {
            service: service.into(),
            endpoint: endpoint(method_id),
            delivered: PaykitAmount::sats(delivered),
            debit: PaykitAmount::sats(debit),
            atomicity: "trusted".into(),
            valid_until_unix: until,
        }
    }

    fn swap_quote(total_fee_sat: u64) -> PubkySwapRouteQuote {
        PubkySwapRouteQuote {
            provider_pubky: "p".into(),
            quote_id: "q".into(),
            endpoint: endpoint("btc-regtest-p2wpkh"),
            delivered_sat: 20_000,
            lock_sat: 20_200,
            debit_sat: 20_000 + total_fee_sat,
            service_fee_sat: 0,
            provider_onchain_fee_sat: 0,
            claim_fee_sat: 200,
            total_fee_sat,
            atomicity: "hash".into(),
            valid_until_unix: 0,
            providers_quoted: 1,
        }
    }

    /// A swap quote with a lockup confirmation and the claim's.
    fn swap(total_fee_sat: u64) -> (PubkySwapRouteQuote, u64) {
        (swap_quote(total_fee_sat), 1_200)
    }

    #[test]
    fn picks_the_route_with_the_lower_fee_and_the_swap_on_a_tie() {
        let service = leg("spark", "btc-regtest-p2wpkh", 20_000, 20_500, 0);
        let pick =
            |swap_fee| cheaper_route(Some(service.clone()), vec![swap(swap_fee)], None, REGTEST);
        assert!(matches!(pick(499), Some(PaykitRoute::Swap { .. })));
        assert!(matches!(pick(500), Some(PaykitRoute::Swap { .. })));
        assert!(matches!(pick(501), Some(PaykitRoute::Service { .. })));
        assert!(matches!(
            cheaper_route(Some(service.clone()), vec![], None, REGTEST),
            Some(PaykitRoute::Service { .. })
        ));
        // No rate compares a leg debiting USDT with a swap's sats fee, so the swap wins.
        let mut usdt_debit = service;
        usdt_debit.debit = PaykitAmount {
            asset: "usdt".into(),
            decimals: 6,
            atomic: 1,
        };
        assert!(matches!(
            cheaper_route(Some(usdt_debit), vec![swap(10_000)], None, REGTEST),
            Some(PaykitRoute::Swap { .. })
        ));
        assert!(cheaper_route(None, vec![], None, REGTEST).is_none());
    }

    #[test]
    fn most_private_takes_a_dearer_swap_over_a_custodial_leg() {
        let service = leg("spark", "btc-regtest-p2wpkh", 20_000, 20_500, 0);
        let pick = |mode| cheaper_route(Some(service.clone()), vec![swap(900)], mode, REGTEST);
        assert!(matches!(pick(None), Some(PaykitRoute::Service { .. })));
        assert!(matches!(
            pick(Some(PaykitRouteMode::MostPrivate)),
            Some(PaykitRoute::Swap { .. })
        ));
    }

    #[test]
    fn fastest_takes_a_quicker_leg_within_the_premium() {
        // The leg delivers on chain after one confirmation, the swap after two, so the leg wins
        // within 1% of the cheaper debit.
        let service = leg("spark", "btc-regtest-p2wpkh", 20_000, 20_150, 0);
        let fastest = Some(PaykitRouteMode::Fastest);
        assert!(matches!(
            cheaper_route(Some(service.clone()), vec![swap(100)], None, REGTEST),
            Some(PaykitRoute::Swap { .. })
        ));
        assert!(matches!(
            cheaper_route(Some(service), vec![swap(100)], fastest, REGTEST),
            Some(PaykitRoute::Service { .. })
        ));
    }

    #[test]
    fn fastest_takes_a_quicker_quote_within_the_premium() {
        // 50 sats dearer on a 20,000-sat payment is within the solver's 1% premium.
        let quote = |fee, eta_s| (swap_quote(fee), eta_s);
        let pick = |mode, swaps: Vec<_>| match cheaper_route(None, swaps, mode, REGTEST) {
            Some(PaykitRoute::Swap { quote }) => quote.total_fee_sat,
            route => panic!("expected a swap, got {route:?}"),
        };
        let fastest = Some(PaykitRouteMode::Fastest);
        let quotes = || vec![quote(300, 7_800), quote(350, 1_200)];
        assert_eq!(pick(None, quotes()), 300);
        assert_eq!(pick(fastest, quotes()), 350);
        // Two lockup confirmations and one both settle within the hour, where cost decides.
        assert_eq!(
            pick(fastest, vec![quote(300, 1_800), quote(350, 1_200)]),
            300
        );
        // Beyond the premium the cheaper quote wins.
        assert_eq!(
            pick(fastest, vec![quote(300, 7_800), quote(600, 1_200)]),
            300
        );
        // The premium is over the cheapest route of all, not the quickest swap: a leg 250 sats
        // over the cheapest swap is out, though within 1% of the quicker one.
        let service = leg("spark", "btc-regtest-p2wpkh", 20_000, 20_350, 0);
        let route = cheaper_route(
            Some(service),
            vec![quote(100, 7_800), quote(250, 1_200)],
            fastest,
            REGTEST,
        );
        assert!(matches!(route, Some(PaykitRoute::Swap { quote }) if quote.total_fee_sat == 250));
    }

    #[test]
    fn a_leg_gate_3_refuses_is_ineligible() {
        // Unknown, `direct` (no routed leg is) and weaker than the default floor.
        for atomicity in ["custom", "direct", "fiat_attested"] {
            let mut service = leg("spark", "btc-regtest-p2wpkh", 20_000, 20_000, 0);
            service.atomicity = atomicity.into();
            assert!(matches!(
                cheaper_route(Some(service.clone()), vec![swap(500)], None, REGTEST),
                Some(PaykitRoute::Swap { .. })
            ));
            assert!(cheaper_route(Some(service), vec![], None, REGTEST).is_none());
        }
    }

    #[test]
    fn most_private_asks_no_provider_when_the_leg_is_as_private() {
        let private = Some(PaykitRouteMode::MostPrivate);
        let ends = |atomicity: &str, mode| {
            let mut service = leg("spark", "btc-regtest-p2wpkh", 20_000, 20_500, 0);
            service.atomicity = atomicity.into();
            ends_swap_discovery(Some(&service), mode, 20_000)
        };
        // A hash- or point-locked leg is no more custodial than a swap and publishes one
        // transaction to its two.
        assert!(ends("hash", private));
        assert!(ends("point", private));
        // A custodial leg, or one Gate 3 refuses, leaves a swap to ask for.
        for atomicity in ["trusted", "escrow", "fiat_attested", "custom"] {
            assert!(!ends(atomicity, private), "{atomicity}");
        }
        // Only `MostPrivate` stops: elsewhere a swap may cost less or settle sooner.
        for mode in [None, Some(PaykitRouteMode::Fastest)] {
            assert!(!ends("hash", mode));
        }
        assert!(!ends_swap_discovery(None, private, 20_000));
    }

    #[test]
    fn drops_edges_above_the_client_fee_cap_and_other_endpoints() {
        // 100 + 50 + 500 = 650 sats on 20,000 is 3.25%: under the 5% cap, over a 3% one.
        let edges = vec![edge("p", "reverse", 100, 10_000, 1_000_000)];
        assert_eq!(
            rank_reverse_edges(
                edges.clone(),
                "btc-regtest-p2wpkh",
                20_000,
                1_000_000,
                500,
                None,
                |_| None
            )
            .len(),
            1
        );
        assert!(rank_reverse_edges(
            edges.clone(),
            "btc-regtest-p2wpkh",
            20_000,
            1_000_000,
            300,
            None,
            |_| None
        )
        .is_empty());
        assert!(rank_reverse_edges(
            edges,
            "btc-regtest-p2tr",
            20_000,
            1_000_000,
            500,
            None,
            |_| None
        )
        .is_empty());
    }
}
