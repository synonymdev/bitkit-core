//! The Payment Endpoint Identifiers the router knows, and the one filter both apps use to tell
//! which of a contact's endpoints a wallet can pay.

use super::types::{
    PaykitEndpoint, PaykitEndpointFilter, PaykitEndpointSkip, SkippedPaykitEndpoint,
};

/// The Lightning rail segment of an identifier.
pub(crate) const LIGHTNING_RAIL: &str = "lightning";

/// Lightning Payment Endpoint Identifiers in the order Bitkit prefers to pay them.
const LIGHTNING_PREFERENCE: [&str; 2] = ["btc-lightning-bolt11", "btc-lightning-lnurl"];

/// On-chain address types in the order Bitkit prefers to pay them.
const ONCHAIN_PREFERENCE: [&str; 4] = ["p2tr", "p2wpkh", "p2sh", "p2pkh"];

/// On-chain rails the apps publish for. The spec has no Testnet4 rail.
const ONCHAIN_RAILS: [&str; 4] = ["bitcoin", "testnet", "signet", "regtest"];

/// Identifiers of other assets, in the order Bitkit prefers to pay them. They name no network, so
/// they are routable on every network and the apps decide whether they hold the asset.
const TOKEN_IDENTIFIERS: [&str; 1] = ["usdt-arbitrum-address"];

/// Decimals of each asset the router knows.
pub(crate) fn asset_decimals(asset: &str) -> Option<u8> {
    match asset {
        "btc" => Some(8),
        "usdt" => Some(6),
        _ => None,
    }
}

/// The rail segment of an on-chain Payment Endpoint Identifier, as the apps publish it. The
/// spec has no Testnet4 rail, so a Testnet4 wallet routes nothing on chain.
pub(crate) fn network_label(network: bitcoin::Network) -> Option<&'static str> {
    match network {
        bitcoin::Network::Bitcoin => Some("bitcoin"),
        bitcoin::Network::Regtest => Some("regtest"),
        bitcoin::Network::Signet => Some("signet"),
        bitcoin::Network::Testnet => Some("testnet"),
        _ => None,
    }
}

/// Whether a balance of `asset` on `rail` can pay an identifier the router knows on `network`:
/// btc on Lightning or on the network's on-chain rail, a token on its identifier's rail. Testnet4
/// has no on-chain rail, so any btc rail passes there; it routes no bitcoin anyway.
pub(crate) fn balance_rail_known(asset: &str, rail: &str, network: bitcoin::Network) -> bool {
    if asset == "btc" {
        return rail == LIGHTNING_RAIL || network_label(network).is_none_or(|label| label == rail);
    }
    TOKEN_IDENTIFIERS.iter().any(|id| {
        id.strip_prefix(asset)
            .and_then(|r| r.strip_prefix('-'))
            .and_then(|r| r.strip_prefix(rail))
            .is_some_and(|r| r.starts_with('-'))
    })
}

/// A known identifier: its asset, its rail and where Bitkit ranks it among endpoints of one asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Identifier<'a> {
    pub asset: &'a str,
    pub rail: &'a str,
    pub preference: usize,
}

/// The identifier `method_id` names, or why the router skips it on `network`.
fn identify(
    method_id: &str,
    network: bitcoin::Network,
) -> Result<Identifier<'_>, PaykitEndpointSkip> {
    if let Some(i) = LIGHTNING_PREFERENCE.iter().position(|id| *id == method_id) {
        // BOLT11 has no Testnet4 currency, so a network without an on-chain rail routes no
        // Lightning either.
        if network_label(network).is_none() {
            return Err(PaykitEndpointSkip::OtherNetwork);
        }
        return Ok(Identifier {
            asset: "btc",
            rail: LIGHTNING_RAIL,
            preference: i,
        });
    }
    if let Some(i) = TOKEN_IDENTIFIERS.iter().position(|id| *id == method_id) {
        let mut parts = method_id.splitn(3, '-');
        let (Some(asset), Some(rail)) = (parts.next(), parts.next()) else {
            return Err(PaykitEndpointSkip::UnknownIdentifier);
        };
        return Ok(Identifier {
            asset,
            rail,
            preference: i,
        });
    }
    let mut parts = method_id.splitn(3, '-');
    let (Some("btc"), Some(rail), Some(kind)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(PaykitEndpointSkip::UnknownIdentifier);
    };
    let Some(i) = ONCHAIN_PREFERENCE.iter().position(|k| *k == kind) else {
        return Err(PaykitEndpointSkip::UnknownIdentifier);
    };
    if !ONCHAIN_RAILS.contains(&rail) {
        return Err(PaykitEndpointSkip::UnknownIdentifier);
    }
    if network_label(network) != Some(rail) {
        return Err(PaykitEndpointSkip::OtherNetwork);
    }
    Ok(Identifier {
        asset: "btc",
        rail,
        preference: LIGHTNING_PREFERENCE.len() + i,
    })
}

/// The identifier of an endpoint the router can pay on `network`, or why it skips it.
pub(crate) fn classify(
    endpoint: &PaykitEndpoint,
    network: bitcoin::Network,
) -> Result<Identifier<'_>, PaykitEndpointSkip> {
    let identifier = identify(&endpoint.method_id, network)?;
    if endpoint.value.trim().is_empty() {
        return Err(PaykitEndpointSkip::EmptyValue);
    }
    Ok(identifier)
}

/// Whether `method_id` is a bitcoin on-chain identifier for `network`.
pub(crate) fn is_onchain(method_id: &str, network: bitcoin::Network) -> bool {
    identify(method_id, network).is_ok_and(|id| id.asset == "btc" && id.rail != LIGHTNING_RAIL)
}

/// Split `endpoints` into those the router can pay on `network` and those it skips, with why.
pub fn filter_endpoints(
    endpoints: &[PaykitEndpoint],
    network: bitcoin::Network,
) -> PaykitEndpointFilter {
    let mut filter = PaykitEndpointFilter {
        routable: vec![],
        skipped: vec![],
    };
    for endpoint in endpoints {
        match classify(endpoint, network) {
            Ok(_) => filter.routable.push(endpoint.clone()),
            Err(reason) => filter.skipped.push(SkippedPaykitEndpoint {
                endpoint: endpoint.clone(),
                reason,
            }),
        }
    }
    filter
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(method_id: &str, value: &str) -> PaykitEndpoint {
        PaykitEndpoint {
            method_id: method_id.into(),
            value: value.into(),
        }
    }

    #[test]
    fn keeps_known_identifiers_and_says_why_it_skips_the_rest() {
        let endpoints = [
            endpoint("btc-lightning-bolt11", "lnbcrt1"),
            endpoint("usdt-arbitrum-address", "0xabc"),
            endpoint("btc-regtest-p2wpkh", "bcrt1q"),
            endpoint("btc-bitcoin-p2tr", "bc1p"),
            endpoint("btc-regtest-p2wsh", "bcrt1q"),
            endpoint("btc-testnet4-p2tr", "tb1p"),
            endpoint("usdc-base-address", "0xdef"),
            endpoint("btc-lightning-lnurl", " "),
        ];
        let filter = filter_endpoints(&endpoints, bitcoin::Network::Regtest);
        assert_eq!(filter.routable, endpoints[..3]);
        let reasons: Vec<_> = filter
            .skipped
            .iter()
            .map(|s| (s.endpoint.method_id.as_str(), s.reason))
            .collect();
        assert_eq!(
            reasons,
            [
                ("btc-bitcoin-p2tr", PaykitEndpointSkip::OtherNetwork),
                ("btc-regtest-p2wsh", PaykitEndpointSkip::UnknownIdentifier),
                ("btc-testnet4-p2tr", PaykitEndpointSkip::UnknownIdentifier),
                ("usdc-base-address", PaykitEndpointSkip::UnknownIdentifier),
                ("btc-lightning-lnurl", PaykitEndpointSkip::EmptyValue),
            ]
        );
    }

    #[test]
    fn routes_usdt_on_every_network_and_no_bitcoin_on_testnet4() {
        let endpoints = [
            endpoint("usdt-arbitrum-address", "0xabc"),
            endpoint("btc-testnet-p2tr", "tb1p"),
            endpoint("btc-lightning-bolt11", "lntb1"),
        ];
        let filter = filter_endpoints(&endpoints, bitcoin::Network::Testnet4);
        assert_eq!(filter.routable, endpoints[..1]);
        assert!(filter
            .skipped
            .iter()
            .all(|s| s.reason == PaykitEndpointSkip::OtherNetwork));
    }
}
