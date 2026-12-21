//! Picks how to pay a Paykit contact. A bitcoin amount is routed by the Paykit Router
//! (`bitcoin.rs`) in the request's mode; another asset is paid directly from a balance of it, or
//! through the service leg that debits least. Every mode pays directly before any service leg.
//! The user never picks the route.

use super::bitcoin::atomicity;
use super::endpoints::{
    asset_decimals, balance_rail_known, classify, is_onchain, Identifier, LIGHTNING_RAIL,
};
use super::errors::PaykitRouteError;
use super::types::{
    PaykitAmount, PaykitEndpoint, PaykitRoute, PaykitRouteRequest, ServiceRouteLeg,
};
use lightning_invoice::{Bolt11Invoice, Currency};
use std::str::FromStr;
use std::time::Duration;

fn invalid(error_details: String) -> PaykitRouteError {
    PaykitRouteError::InvalidRequest { error_details }
}

/// Fails when `amount`'s asset is unknown or its decimals differ from the identifier table's.
fn check_amount(amount: &PaykitAmount, what: &str) -> Result<(), PaykitRouteError> {
    match asset_decimals(&amount.asset) {
        Some(decimals) if decimals == amount.decimals => Ok(()),
        Some(decimals) => Err(invalid(format!(
            "{what} has {} decimals for {}, which has {decimals}",
            amount.decimals, amount.asset
        ))),
        None => Err(invalid(format!(
            "{what} is in unknown asset '{}'",
            amount.asset
        ))),
    }
}

/// Fails on an amount or leg debit that isn't positive, an asset with the wrong decimals, a
/// balance on a rail that can't pay its asset on `network` (it would read as zero), two balances
/// for one asset and rail, or legs debiting different assets, which can't be compared without a
/// rate.
fn validate(
    request: &PaykitRouteRequest,
    network: bitcoin::Network,
) -> Result<(), PaykitRouteError> {
    check_amount(&request.amount, "amount")?;
    if request.amount.atomic == 0 {
        return Err(invalid("amount must be positive".into()));
    }
    for (i, balance) in request.balances.iter().enumerate() {
        check_amount(&balance.amount, "a balance")?;
        if !balance_rail_known(&balance.amount.asset, &balance.rail, network) {
            return Err(invalid(format!(
                "a balance of {} on {}, which can't pay it on {network}",
                balance.amount.asset, balance.rail
            )));
        }
        if request.balances[..i]
            .iter()
            .any(|b| b.rail == balance.rail && b.amount.asset == balance.amount.asset)
        {
            return Err(invalid(format!(
                "two balances of {} on {}",
                balance.amount.asset, balance.rail
            )));
        }
    }
    for leg in &request.service_legs {
        check_amount(&leg.delivered, "a leg's delivered amount")?;
        check_amount(&leg.debit, "a leg's debit")?;
        if leg.debit.atomic == 0 {
            return Err(invalid("a leg's debit must be positive".into()));
        }
    }
    if let Some(first) = request.service_legs.first() {
        if request
            .service_legs
            .iter()
            .any(|leg| leg.debit.asset != first.debit.asset)
        {
            return Err(invalid("service legs debit different assets".into()));
        }
    }
    Ok(())
}

/// The contact's endpoints the router can pay in `asset` on `network`, in the order Bitkit
/// prefers to pay them.
fn candidates<'a>(
    endpoints: &'a [PaykitEndpoint],
    asset: &str,
    network: bitcoin::Network,
) -> Vec<(&'a PaykitEndpoint, Identifier<'a>)> {
    let mut candidates: Vec<_> = endpoints
        .iter()
        .filter_map(|e| classify(e, network).ok().map(|id| (e, id)))
        .filter(|(_, id)| id.asset == asset)
        .collect();
    candidates.sort_by_key(|(_, id)| id.preference);
    candidates
}

/// Whether a Lightning endpoint's value can pay `amount_sat` now. A BOLT11 invoice must be for
/// the wallet's network, unexpired at `now_unix` and amountless or for exactly the amount. An
/// LNURL is only checked for a value, since checking it needs a network call. A network with no
/// invoice currency pays neither.
fn lightning_payable(
    endpoint: &PaykitEndpoint,
    amount_sat: u64,
    network: bitcoin::Network,
    now_unix: u64,
) -> bool {
    let Some(currency) = invoice_currency(network) else {
        return false;
    };
    if endpoint.method_id != "btc-lightning-bolt11" {
        return true;
    }
    let Ok(invoice) = Bolt11Invoice::from_str(endpoint.value.trim()) else {
        return false;
    };
    invoice.currency() == currency
        && !invoice.would_expire(Duration::from_secs(now_unix))
        && invoice
            .amount_milli_satoshis()
            .is_none_or(|msat| msat == amount_sat.saturating_mul(1000))
}

/// The invoice currency of the wallet's network, spelled out: `Currency::from` has no Testnet4
/// arm, so it panics in debug builds and reads Testnet4 as Regtest in release. Like on chain,
/// Testnet4 has no rail, so it routes no Lightning.
fn invoice_currency(network: bitcoin::Network) -> Option<Currency> {
    match network {
        bitcoin::Network::Bitcoin => Some(Currency::Bitcoin),
        bitcoin::Network::Testnet => Some(Currency::BitcoinTestnet),
        bitcoin::Network::Signet => Some(Currency::Signet),
        bitcoin::Network::Regtest => Some(Currency::Regtest),
        _ => None,
    }
}

/// The endpoint a balance of the amount's asset pays now, Lightning first.
fn direct_endpoint(
    request: &PaykitRouteRequest,
    network: bitcoin::Network,
    now_unix: u64,
) -> Option<&PaykitEndpoint> {
    let amount = &request.amount;
    candidates(&request.contact_endpoints, &amount.asset, network)
        .into_iter()
        .find(|(endpoint, id)| {
            request.spendable(id.asset, id.rail) >= amount.atomic
                && (id.rail != LIGHTNING_RAIL
                    || lightning_payable(endpoint, amount.atomic, network, now_unix))
        })
        .map(|(endpoint, _)| endpoint)
}

/// The contact's bitcoin on-chain endpoint for `network` Bitkit prefers to pay, among those whose
/// value parses as an address of the network and type the identifier names, as the Paykit Router
/// pays.
pub(crate) fn onchain_endpoint(
    endpoints: &[PaykitEndpoint],
    network: bitcoin::Network,
) -> Option<&PaykitEndpoint> {
    candidates(endpoints, "btc", network)
        .into_iter()
        .map(|(endpoint, _)| endpoint)
        .filter(|endpoint| is_onchain(&endpoint.method_id, network))
        .find(|endpoint| super::bitcoin::onchain_payable(endpoint, network))
}

/// The leg that debits least among those delivering exactly the request's amount to a
/// non-Lightning endpoint of its asset the contact published, whose quote still holds at
/// `now_unix`. Lightning endpoints take no leg: a balance that reaches Lightning pays them
/// directly.
fn best_service_leg(
    request: &PaykitRouteRequest,
    network: bitcoin::Network,
    now_unix: u64,
) -> Option<ServiceRouteLeg> {
    let amount = &request.amount;
    request
        .service_legs
        .iter()
        .filter(|leg| request.contact_endpoints.contains(&leg.endpoint))
        .filter(|leg| {
            classify(&leg.endpoint, network)
                .is_ok_and(|id| id.asset == amount.asset && id.rail != LIGHTNING_RAIL)
        })
        .filter(|leg| leg.delivered == *amount)
        .filter(|leg| {
            leg.debit.asset != leg.delivered.asset || leg.debit.atomic >= leg.delivered.atomic
        })
        .filter(|leg| leg.valid_until_unix == 0 || leg.valid_until_unix > now_unix)
        // Gate 3 fails closed: a leg whose atomicity the Paykit Router doesn't know is ineligible.
        .filter(|leg| atomicity(&leg.atomicity).is_some())
        .min_by_key(|leg| leg.debit.atomic)
        .cloned()
}

/// Pick the route for paying `request.amount` to a contact at `now_ms`, in milliseconds since the
/// Unix epoch.
pub fn route_payment(
    request: &PaykitRouteRequest,
    network: bitcoin::Network,
    now_ms: u64,
) -> Result<PaykitRoute, PaykitRouteError> {
    validate(request, network)?;
    if request.amount.asset == "btc" {
        return super::bitcoin::route_bitcoin(request, network, now_ms);
    }
    Ok(route_by_rules(request, network, now_ms / 1_000))
}

/// The route the rules give at `now_unix`: a direct endpoint, else the leg that debits least. They
/// route every asset but bitcoin, which the Paykit Router ranks, and are the router bitcoin had
/// before the Paykit Router, which the side-by-side tests compare it with.
pub(super) fn route_by_rules(
    request: &PaykitRouteRequest,
    network: bitcoin::Network,
    now_unix: u64,
) -> PaykitRoute {
    if let Some(endpoint) = direct_endpoint(request, network, now_unix) {
        return PaykitRoute::Direct {
            endpoint: endpoint.clone(),
        };
    }
    match best_service_leg(request, network, now_unix) {
        Some(leg) => PaykitRoute::Service { leg },
        None => super::bitcoin::no_route(),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::modules::paykit_route::network_label;
    use crate::modules::paykit_route::PaykitBalance;
    use bitcoin::hashes::{sha256, Hash as _};
    use bitcoin::secp256k1::{Secp256k1, SecretKey};
    use lightning_invoice::{InvoiceBuilder, PaymentSecret};

    pub(crate) const NOW: u64 = 1_000;
    const NOW_MS: u64 = NOW * 1_000;

    /// A signed invoice created at `NOW - 10` that expires `expiry_secs` later.
    pub(crate) fn bolt11(currency: Currency, amount_msat: Option<u64>, expiry_secs: u64) -> String {
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0xab; 32]).unwrap();
        let mut builder = InvoiceBuilder::new(currency)
            .payment_hash(sha256::Hash::from_byte_array([1u8; 32]))
            .payment_secret(PaymentSecret([2u8; 32]))
            .duration_since_epoch(Duration::from_secs(NOW - 10))
            .expiry_time(Duration::from_secs(expiry_secs))
            .min_final_cltv_expiry_delta(144)
            .description("paykit".into());
        if let Some(msat) = amount_msat {
            builder = builder.amount_milli_satoshis(msat);
        }
        builder
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &key))
            .unwrap()
            .to_string()
    }

    /// An address of the network and type `method_id` names, from a key derived from `seed`.
    pub(crate) fn address(method_id: &str, seed: u8) -> String {
        use bitcoin::{Address, CompressedPublicKey};
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[seed; 32])
            .unwrap()
            .public_key(&secp);
        let compressed = CompressedPublicKey(key);
        let mut parts = method_id.split('-').skip(1);
        let network = match parts.next().unwrap() {
            "bitcoin" => bitcoin::Network::Bitcoin,
            "testnet" => bitcoin::Network::Testnet,
            "signet" => bitcoin::Network::Signet,
            _ => bitcoin::Network::Regtest,
        };
        match parts.next().unwrap() {
            "p2tr" => Address::p2tr(&secp, key.x_only_public_key().0, None, network),
            "p2wpkh" => Address::p2wpkh(&compressed, network),
            "p2sh" => Address::p2shwpkh(&compressed, network),
            _ => Address::p2pkh(compressed, network),
        }
        .to_string()
    }

    /// An endpoint the contact published; a BOLT11 endpoint holds a payable regtest invoice and an
    /// on-chain one an address of its network and type.
    fn endpoint(method_id: &str) -> PaykitEndpoint {
        let value = match method_id {
            "btc-lightning-bolt11" => bolt11(Currency::Regtest, Some(20_000_000), 3_600),
            "btc-lightning-lnurl" | "usdt-arbitrum-address" => "v".into(),
            _ => address(method_id, 0xcd),
        };
        PaykitEndpoint {
            method_id: method_id.into(),
            value,
        }
    }

    fn leg(method_id: &str, delivered: u64, debit: u64, until: u64) -> ServiceRouteLeg {
        ServiceRouteLeg {
            service: "spark".into(),
            endpoint: endpoint(method_id),
            delivered: PaykitAmount::sats(delivered),
            debit: PaykitAmount::sats(debit),
            atomicity: "trusted".into(),
            valid_until_unix: until,
        }
    }

    fn request(
        endpoints: &[&str],
        lightning: u64,
        onchain: u64,
        legs: Vec<ServiceRouteLeg>,
    ) -> PaykitRouteRequest {
        PaykitRouteRequest {
            amount: PaykitAmount::sats(20_000),
            contact_endpoints: endpoints.iter().map(|id| endpoint(id)).collect(),
            balances: balances(lightning, "regtest", onchain),
            service_legs: legs,
            providers: vec![],
            fee_rate_sat_vb: 2,
            mode: None,
        }
    }

    fn balances(lightning: u64, onchain_rail: &str, onchain: u64) -> Vec<PaykitBalance> {
        vec![
            PaykitBalance {
                rail: "lightning".into(),
                amount: PaykitAmount::sats(lightning),
            },
            PaykitBalance {
                rail: onchain_rail.into(),
                amount: PaykitAmount::sats(onchain),
            },
        ]
    }

    fn usdt(atomic: u64) -> PaykitAmount {
        PaykitAmount {
            asset: "usdt".into(),
            decimals: 6,
            atomic,
        }
    }

    fn route(request: PaykitRouteRequest) -> PaykitRoute {
        route_payment(&request, bitcoin::Network::Regtest, NOW_MS).unwrap()
    }

    fn direct(method_id: &str) -> PaykitRoute {
        PaykitRoute::Direct {
            endpoint: endpoint(method_id),
        }
    }

    #[test]
    fn pays_lightning_first_then_the_preferred_onchain_endpoint() {
        let all = [
            "btc-regtest-p2pkh",
            "btc-bitcoin-p2tr",
            "btc-regtest-p2wpkh",
            "btc-lightning-lnurl",
            "btc-lightning-bolt11",
        ];
        assert_eq!(
            route(request(&all, 20_000, 20_000, vec![])),
            direct("btc-lightning-bolt11")
        );
        assert_eq!(
            route(request(&all[..4], 20_000, 0, vec![])),
            direct("btc-lightning-lnurl")
        );
        assert_eq!(
            route(request(&all, 19_999, 20_000, vec![])),
            direct("btc-regtest-p2wpkh")
        );
    }

    #[test]
    fn pays_directly_before_any_service_leg() {
        let legs = vec![leg("btc-regtest-p2tr", 20_000, 20_000, 0)];
        assert_eq!(
            route(request(&["btc-regtest-p2tr"], 0, 20_000, legs)),
            direct("btc-regtest-p2tr")
        );
    }

    #[test]
    fn withdraws_through_the_cheapest_live_leg_to_a_published_endpoint() {
        let legs = vec![
            leg("btc-regtest-p2wpkh", 20_000, 20_900, 0),
            // The Paykit Router uses a quote only while it holds 5 s past now.
            leg("btc-regtest-p2wpkh", 20_000, 20_400, NOW + 5),
            leg("btc-regtest-p2tr", 20_000, 20_001, 0),
            leg("btc-regtest-p2wpkh", 20_000, 20_100, NOW + 4),
            leg("btc-regtest-p2wpkh", 19_000, 19_100, 0),
            leg("btc-regtest-p2wpkh", 20_000, 19_999, 0),
        ];
        let PaykitRoute::Service { leg } = route(request(&["btc-regtest-p2wpkh"], 0, 0, legs))
        else {
            panic!("expected a service route");
        };
        assert_eq!(leg.debit.atomic, 20_400);
    }

    #[test]
    fn ignores_legs_to_endpoints_off_this_network_or_off_chain() {
        let legs = vec![
            leg("btc-bitcoin-p2tr", 20_000, 20_001, 0),
            leg("btc-lightning-bolt11", 20_000, 20_001, 0),
        ];
        let published = ["btc-bitcoin-p2tr", "btc-lightning-bolt11"];
        assert!(matches!(
            route(request(&published, 0, 0, legs)),
            PaykitRoute::None { .. }
        ));
    }

    #[test]
    fn skips_bolt11_invoices_it_cannot_pay_now() {
        let unpayable = [
            bolt11(Currency::Bitcoin, Some(20_000_000), 3_600),
            bolt11(Currency::Regtest, Some(20_000_000), 5),
            bolt11(Currency::Regtest, Some(19_000_000), 3_600),
            "not an invoice".into(),
        ];
        for value in unpayable {
            let mut request = request(&["btc-regtest-p2wpkh"], 20_000, 20_000, vec![]);
            request.contact_endpoints.push(PaykitEndpoint {
                method_id: "btc-lightning-bolt11".into(),
                value,
            });
            assert_eq!(route(request), direct("btc-regtest-p2wpkh"));
        }
        let mut amountless = request(&[], 20_000, 0, vec![]);
        amountless.contact_endpoints.push(PaykitEndpoint {
            method_id: "btc-lightning-bolt11".into(),
            value: bolt11(Currency::Regtest, None, 3_600),
        });
        assert!(matches!(route(amountless), PaykitRoute::Direct { .. }));
        let mut empty_lnurl = request(&[], 20_000, 0, vec![]);
        empty_lnurl.contact_endpoints.push(PaykitEndpoint {
            method_id: "btc-lightning-lnurl".into(),
            value: " ".into(),
        });
        assert!(matches!(route(empty_lnurl), PaykitRoute::None { .. }));
    }

    #[test]
    fn swaps_skip_an_onchain_endpoint_that_is_no_address_of_its_type() {
        let net = bitcoin::Network::Regtest;
        let mut bad = endpoint("btc-regtest-p2tr");
        bad.value = "not-an-address".into();
        let mut wrong_type = endpoint("btc-regtest-p2wpkh");
        wrong_type.value = address("btc-regtest-p2tr", 0xcd);
        let good = endpoint("btc-regtest-p2pkh");
        let all = vec![bad.clone(), wrong_type.clone(), good.clone()];
        assert_eq!(onchain_endpoint(&all, net), Some(&good));
        assert_eq!(onchain_endpoint(&[bad, wrong_type], net), None);
    }

    #[test]
    fn ignores_legs_to_an_address_the_contact_did_not_publish() {
        let mut other = leg("btc-regtest-p2wpkh", 20_000, 20_001, 0);
        other.endpoint.value = "other".into();
        assert!(matches!(
            route(request(&["btc-regtest-p2wpkh"], 0, 0, vec![other])),
            PaykitRoute::None { .. }
        ));
    }

    #[test]
    fn pays_on_chain_endpoints_of_each_network_rail() {
        let rails = [
            (bitcoin::Network::Bitcoin, "btc-bitcoin-p2tr"),
            (bitcoin::Network::Testnet, "btc-testnet-p2tr"),
            (bitcoin::Network::Signet, "btc-signet-p2tr"),
            (bitcoin::Network::Regtest, "btc-regtest-p2tr"),
        ];
        let published: Vec<&str> = rails.iter().map(|(_, id)| *id).collect();
        for (network, id) in rails {
            let mut request = request(&published, 0, 20_000, vec![]);
            request.balances = balances(0, network_label(network).unwrap(), 20_000);
            assert_eq!(
                route_payment(&request, network, NOW_MS).unwrap(),
                direct(id)
            );
        }
        // Testnet4 has no rail: no on-chain endpoint, leg or invoice of any other network is paid.
        let legs = vec![leg("btc-testnet-p2tr", 20_000, 20_001, 0)];
        let mut published = published;
        published.push("btc-lightning-lnurl");
        let mut request = request(&published, 20_000, 20_000, legs);
        for currency in [Currency::Regtest, Currency::BitcoinTestnet] {
            request.contact_endpoints.push(PaykitEndpoint {
                method_id: "btc-lightning-bolt11".into(),
                value: bolt11(currency, None, 3_600),
            });
        }
        assert!(matches!(
            route_payment(&request, bitcoin::Network::Testnet4, NOW_MS).unwrap(),
            PaykitRoute::None { .. }
        ));
    }

    #[test]
    fn explains_when_nothing_reaches_the_contact() {
        assert_eq!(
            route(request(&["btc-lightning-bolt11"], 19_999, 0, vec![])),
            PaykitRoute::None {
                reason: "No balance can reach an endpoint this contact accepts.".into()
            }
        );
        assert!(route_payment(
            &PaykitRouteRequest {
                amount: PaykitAmount::sats(0),
                ..request(&[], 0, 0, vec![])
            },
            bitcoin::Network::Regtest,
            NOW_MS
        )
        .is_err());
    }

    #[test]
    fn pays_a_usdt_endpoint_from_a_usdt_balance_and_never_bitcoin_from_it() {
        let published = ["usdt-arbitrum-address", "btc-regtest-p2wpkh"];
        let mut paid = request(&published, 0, 0, vec![]);
        paid.amount = usdt(5_000_000);
        paid.balances.push(PaykitBalance {
            rail: "arbitrum".into(),
            amount: usdt(5_000_000),
        });
        assert_eq!(route(paid.clone()), direct("usdt-arbitrum-address"));
        // A USDT balance pays only USDT, and a bitcoin amount never picks the USDT endpoint.
        paid.amount = PaykitAmount::sats(5_000_000);
        assert!(matches!(route(paid), PaykitRoute::None { .. }));
        let mut usdt_short = request(&published, 20_000, 20_000, vec![]);
        usdt_short.amount = usdt(20_000);
        assert!(matches!(route(usdt_short), PaykitRoute::None { .. }));
    }

    #[test]
    fn pays_usdt_through_a_leg_debiting_sats() {
        let mut to_usdt = leg("usdt-arbitrum-address", 0, 9_000, 0);
        to_usdt.delivered = usdt(5_000_000);
        let mut dearer = to_usdt.clone();
        dearer.debit = PaykitAmount::sats(9_500);
        let mut short = to_usdt.clone();
        short.delivered = usdt(4_999_999);
        // Cheaper, but with an atomicity the Paykit Router doesn't know.
        let mut unknown = to_usdt.clone();
        unknown.debit = PaykitAmount::sats(8_000);
        unknown.atomicity = "custom".into();
        let mut request = request(
            &["usdt-arbitrum-address"],
            20_000,
            0,
            vec![dearer, short, unknown, to_usdt],
        );
        request.amount = usdt(5_000_000);
        let PaykitRoute::Service { leg } = route(request) else {
            panic!("expected a service route");
        };
        assert_eq!(leg.debit, PaykitAmount::sats(9_000));
    }

    #[test]
    fn refuses_amounts_it_cannot_compare_or_read() {
        let refused = |change: &dyn Fn(&mut PaykitRouteRequest)| {
            let mut request = request(&["btc-regtest-p2wpkh"], 0, 20_000, vec![]);
            change(&mut request);
            route_payment(&request, bitcoin::Network::Regtest, NOW_MS).is_err()
        };
        assert!(refused(&|r| r.amount.decimals = 6));
        assert!(refused(&|r| r.amount.asset = "usdc".into()));
        assert!(refused(&|r| r.balances.push(r.balances[0].clone())));
        assert!(refused(&|r| {
            let mut free = leg("usdt-arbitrum-address", 0, 0, 0);
            free.delivered = usdt(1);
            r.service_legs = vec![free];
        }));
        assert!(refused(&|r| {
            let mut usdt_debit = leg("btc-regtest-p2wpkh", 20_000, 0, 0);
            usdt_debit.debit = usdt(30_000_000);
            r.service_legs = vec![leg("btc-regtest-p2wpkh", 20_000, 20_100, 0), usdt_debit];
        }));
        assert!(!refused(&|_| {}));
    }

    #[test]
    fn refuses_balances_on_rails_that_cannot_pay_their_asset() {
        let refused = |change: &dyn Fn(&mut PaykitRouteRequest)| {
            let mut request = request(&["btc-regtest-p2wpkh"], 0, 20_000, vec![]);
            change(&mut request);
            route_payment(&request, bitcoin::Network::Regtest, NOW_MS).is_err()
        };
        assert!(refused(&|r| r.balances = balances(0, "bitcoin", 20_000)));
        assert!(refused(&|r| r.balances = balances(0, "onchain", 20_000)));
        assert!(refused(&|r| r.balances.push(PaykitBalance {
            rail: "lightning".into(),
            amount: usdt(1),
        })));
        assert!(!refused(&|r| r.balances.push(PaykitBalance {
            rail: "arbitrum".into(),
            amount: usdt(1),
        })));
    }
}
