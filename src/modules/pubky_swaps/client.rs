//! The `swap/1` flow for a Paykit payment: route, commit, claim.
//!
//! Message mapping (Paykit Capabilities §13.1): `rfq` is pubky-swap's `QuoteRequest`, `quote`
//! is `Quote`, `commit` is `SwapRequest`, `contract` is `SwapAccept`, `refusal` is `Reject`.
//! Here they travel over iroh `direct/1`, which §13.1 allows for the same payloads.

use std::collections::HashMap;
use std::future::Future;
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use bitcoin::{Address, OutPoint, ScriptBuf};
use electrum_client::{Client as ElectrumClient, ConfigBuilder, ElectrumApi};
use once_cell::sync::Lazy;
use swap_common::htlc::build_htlc_script;
use swap_common::messages::{
    OfferRequest, Quote, QuoteRequest, Reject, SwapAccept, SwapListRequest, SwapMessage, SwapOffer,
    SwapRequest, SwapScript, SwapStatusRequest, SwapStatusSnapshot, SwapWakeCapability,
    WakeCapability, CLAIMABLE_HINT_FEATURE, PAYKIT_CAP_FEATURE, PROTOCOL_VERSION,
    SWAP_LIST_FEATURE, SWAP_WAKE_FEATURE, SWAP_WAKE_TOPIC, WAKE_TOKEN_MAX_LEN,
};
use swap_common::onchain::{build_claim_tx, estimate_spend_fee, spend_vsize};
use swap_common::paykit_cap::{CapMessage, ContractReply, SignedQuote};
use swap_common::timelock::TimelockParams;
use swap_common::validate::{
    min_reverse_lockup_sat, validate_accept, validate_hold_invoice, validate_quote,
    verify_contract, ClientPolicy, DecodedHoldInvoice,
};
use swap_common::SwapDirection;
use uuid::Uuid;

use super::cap::CapSession;
use super::claim;
use super::errors::PubkySwapError;
use super::keys;
use super::router;
use super::store::{self, SwapRecord, WipeCount};
use super::transport::{bare_pubky, DirectClient};
use super::types::*;
use crate::ffi_guard::{join_error_message, lock_or_recover, run_blocking};
use crate::modules::paykit_route::{self, PaykitRouteMode};
use paykit_router::bitcoin::BITCOIN_CONFIRMATION_S;

/// The offer feature for requests over `direct/1`, which signed negotiation needs beside
/// `paykit-cap-v1`. swap-common names no constant for it.
const DIRECT_RPC_FEATURE: &str = "direct-rpc-v1";
/// How long a candidate provider has to answer an offer request.
const OFFER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
/// Most candidates asked for an offer per payment: each is a connection and an address lookup
/// through iroh's n0 discovery, which sees which keys the wallet looks up.
const MAX_CANDIDATES: usize = 30;
const ELECTRUM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// How long the wallet keeps asking about a swap request the provider is still admitting.
const PENDING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const PENDING_POLL: std::time::Duration = std::time::Duration::from_secs(2);
/// Most pages read from one provider's swap list on restore.
const MAX_LIST_PAGES: usize = 100;
/// The `WakeCapability` version providers take.
const WAKE_CAPABILITY_VERSION: u16 = 1;

/// Quotes the router fetched, kept until the wallet commits to one of them.
///
/// Locked with `lock_or_recover`: entries are inserted and removed whole, and a quote taken from
/// here is checked again against the provider's contract before anything is saved or paid.
static QUOTES: Lazy<Mutex<HashMap<String, CachedQuote>>> = Lazy::new(Default::default);

const QUOTES_LOCK: &str = "pubky swaps quotes";

#[derive(Clone)]
struct CachedQuote {
    route: PubkySwapRouteQuote,
    quote: Quote,
    network: bitcoin::Network,
    /// The signed quote and the request it answered, which the commit carries and is checked
    /// against.
    request: QuoteRequest,
    signed: SignedQuote,
    /// The delegated key the quote was signed by, if not the provider's own.
    delegated_signer: Option<String>,
    takes_wake: bool,
}

/// A quote whose signature checked out, with what committing to it needs.
struct SignedRoute {
    quote: Quote,
    request: QuoteRequest,
    signed: SignedQuote,
    delegated_signer: Option<String>,
    /// Whether the provider takes a wake capability for the swap this quote starts.
    takes_wake: bool,
}

pub(super) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(super) fn policy(network: bitcoin::Network) -> ClientPolicy {
    ClientPolicy::for_network(network, TimelockParams::default())
}

fn refused(reject: Reject) -> PubkySwapError {
    PubkySwapError::Refused {
        code: reject.code.unwrap_or_else(|| "unknown".into()),
        reason: reject.reason,
    }
}

fn unexpected(what: &str, got: &SwapMessage) -> PubkySwapError {
    PubkySwapError::transport(format!("expected {what}, got {got:?}"))
}

fn identity_pubky(secret: &[u8; 32]) -> String {
    pubky::Keypair::from_secret(secret).public_key().to_z32()
}

/// Trims like the Paykit Router's on-chain check, so an endpoint the router accepts parses here
/// too.
pub(super) fn parse_address(
    address: &str,
    network: bitcoin::Network,
) -> Result<Address, PubkySwapError> {
    Address::from_str(address.trim())
        .map_err(|e| PubkySwapError::invalid(format!("address: {e}")))?
        .require_network(network)
        .map_err(|e| PubkySwapError::invalid(format!("address: {e}")))
}

/// The wallet's fee for claiming the provider's lockup to `destination`.
fn claim_fee(destination: &ScriptBuf, fee_rate_sat_vb: u64) -> Result<u64, PubkySwapError> {
    // Only the shape matters for the size: a real contract has the same lengths.
    let key = keys::swap_keys(
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        None,
        &[0; 32],
    )?;
    let script = build_htlc_script(&[0; 32], &key.claim_pubkey, &key.claim_pubkey, 1_000_000);
    Ok(estimate_spend_fee(
        fee_rate_sat_vb.max(1),
        spend_vsize(&script, destination, true),
    ))
}

async fn fetch_offer(client: &DirectClient, provider: &str) -> Result<SwapOffer, PubkySwapError> {
    let request = SwapMessage::OfferRequest(OfferRequest {
        request_id: Some(Uuid::new_v4()),
    });
    match client.request(provider, &request).await? {
        SwapMessage::Offer(offer) => Ok(offer),
        SwapMessage::Reject(reject) => Err(refused(reject)),
        other => Err(unexpected("Offer", &other)),
    }
}

/// The `swap/1` edges a provider advertises right now.
pub async fn provider_edges(
    provider: String,
    mnemonic: String,
    bip39_passphrase: Option<String>,
) -> Result<Vec<SwapRouteEdge>, PubkySwapError> {
    let secret = keys::identity_secret(&mnemonic, bip39_passphrase.as_deref())?;
    let client = DirectClient::bind(secret).await?;
    let offer = fetch_offer(&client, bare_pubky(&provider)).await;
    client.close().await;
    Ok(router::edges_from_offer(&offer?))
}

/// A signed quote for `lock_sat` from `offer`'s provider (`paykit-cap.rfq`), refused unless it
/// is signed by the provider's key or the key it delegates to, and binds this wallet, the
/// provider and the request.
async fn quote_edge(
    client: &DirectClient,
    identity: &str,
    offer: &SwapOffer,
    lock_sat: u64,
    network: bitcoin::Network,
) -> Result<SignedRoute, PubkySwapError> {
    let request = QuoteRequest {
        request_id: Some(Uuid::new_v4()),
        offer_id: offer.offer_id,
        client_pkarr: identity.to_string(),
        direction: SwapDirection::Reverse,
        amount_sat: lock_sat,
        protocol_version: PROTOCOL_VERSION,
        features: quote_features(offer),
    };
    let mut session = CapSession::new(client, identity, &offer.provider_pkarr)?;
    let (reply, signed) = session
        .ask(&SwapMessage::QuoteRequest(request.clone()))
        .await?;
    let (quote, signed) = match (reply, signed) {
        (SwapMessage::Quote(quote), CapMessage::Quote(signed)) => (quote, signed),
        (SwapMessage::Reject(reject), _) => return Err(refused(reject)),
        (other, _) => return Err(unexpected("Quote", &other)),
    };
    validate_quote(&quote, &request, now_unix(), &policy(network))
        .map_err(PubkySwapError::validation)?;
    Ok(SignedRoute {
        quote,
        request,
        signed,
        delegated_signer: session.delegated_signer(),
        takes_wake: takes_wake(offer),
    })
}

fn offers(offer: &SwapOffer, feature: &str) -> bool {
    offer.features.iter().any(|f| f == feature)
}

/// What a reverse quote request asks for: the claimable hint, from a provider that sends it.
fn quote_features(offer: &SwapOffer) -> Vec<String> {
    if offers(offer, CLAIMABLE_HINT_FEATURE) {
        vec![CLAIMABLE_HINT_FEATURE.to_string()]
    } else {
        vec![]
    }
}

/// Whether the provider takes a wake capability for a swap quoted with the claimable hint.
fn takes_wake(offer: &SwapOffer) -> bool {
    offers(offer, SWAP_WAKE_FEATURE) && offers(offer, CLAIMABLE_HINT_FEATURE)
}

/// Whether an offer takes signed negotiation over `direct/1`. Others are skipped: their quotes
/// and contracts would be unsigned.
fn negotiates_signed(offer: &SwapOffer) -> bool {
    [PAYKIT_CAP_FEATURE, DIRECT_RPC_FEATURE]
        .iter()
        .all(|feature| offer.features.iter().any(|f| f == feature))
}

/// The service leg `paykit_route` picks for `request` now, or, as `Err`, the route it picks when
/// that is neither a leg nor none.
fn service_leg(
    request: &PaykitRouteRequest,
    network: bitcoin::Network,
) -> Result<Result<Option<ServiceRouteLeg>, PaykitRoute>, PubkySwapError> {
    Ok(
        match paykit_route::route_payment(request, network, now_ms())
            .map_err(PubkySwapError::invalid)?
        {
            PaykitRoute::Service { leg } => Ok(Some(leg)),
            PaykitRoute::None { .. } => Ok(None),
            route => Err(route),
        },
    )
}

/// Pick the route for a Paykit payment. The user never picks a swap: one is used only when no
/// rail the wallet holds reaches an endpoint the contact published.
pub async fn route_paykit_payment(
    request: PaykitRouteRequest,
    network: bitcoin::Network,
    mnemonic: String,
    bip39_passphrase: Option<String>,
    started: WipeCount,
) -> Result<PaykitRoute, PubkySwapError> {
    let service = match service_leg(&request, network)? {
        Ok(leg) => leg,
        Err(route) => return Ok(route),
    };
    // A swap delivers bitcoin on chain, so only a bitcoin amount takes one.
    let onchain = (request.amount.asset == "btc")
        .then(|| paykit_route::onchain_endpoint(&request.contact_endpoints, network).cloned())
        .flatten();
    let discovers = onchain.is_some()
        && !request.providers.is_empty()
        && !router::ends_swap_discovery(service.as_ref(), request.mode, request.amount.atomic);
    let mut swap_error = None;
    let swaps = match &onchain {
        Some(onchain) if discovers => {
            match best_swap_route(
                &request,
                onchain.clone(),
                network,
                &mnemonic,
                bip39_passphrase.as_deref(),
                started,
            )
            .await
            {
                Ok(swaps) => swaps,
                Err(e) if service.is_some() => {
                    log::warn!("pubky swaps: no swap route, paying through a service: {e}");
                    swap_error = Some(e);
                    vec![]
                }
                Err(e) => return Err(e),
            }
        }
        _ => vec![],
    };
    // Swap discovery takes a while, so the leg's quote may have gone stale meanwhile: pick the
    // leg again.
    let service = if discovers {
        match service_leg(&request, network)? {
            Ok(leg) => leg,
            Err(route) => return Ok(route),
        }
    } else {
        service
    };
    if let (None, true, Some(e)) = (&service, swaps.is_empty(), swap_error) {
        return Err(e);
    }
    Ok(
        router::cheaper_route(service, swaps, request.mode, network).unwrap_or_else(|| {
            PaykitRoute::None {
                reason: if onchain.is_none() {
                    "No balance can reach an endpoint this contact accepts."
                } else if request.providers.is_empty() {
                    "No swap provider is set up."
                } else if network == bitcoin::Network::Bitcoin {
                    "Swap routes are not available on mainnet yet."
                } else {
                    "No swap provider can route this payment right now."
                }
                .into(),
            }
        }),
    )
}

/// The usable firm quotes from the trusted Pubky Swaps providers for delivering the request's
/// amount to `onchain`, each with its expected seconds to settle and cached for `commit_route`;
/// `MostPrivate` stops at the first.
async fn best_swap_route(
    request: &PaykitRouteRequest,
    onchain: PaykitEndpoint,
    network: bitcoin::Network,
    mnemonic: &str,
    bip39_passphrase: Option<&str>,
    started: WipeCount,
) -> Result<Vec<(PubkySwapRouteQuote, u64)>, PubkySwapError> {
    // The claim is broadcast at one fee and only rebroadcast, never bumped: until it can be, a
    // claim stuck below the market could lose the whole debit, so mainnet takes no swap route.
    // Service legs still route there.
    if network == bitcoin::Network::Bitcoin {
        return Ok(vec![]);
    }
    let amount = request.amount.atomic;
    let lightning_spendable_sat = request.spendable("btc", paykit_route::LIGHTNING_RAIL);
    let destination = parse_address(&onchain.value, network)?.script_pubkey();
    let claim_fee_sat = claim_fee(&destination, request.fee_rate_sat_vb)?;
    let lock_sat = amount
        .checked_add(claim_fee_sat)
        .ok_or_else(|| PubkySwapError::invalid("amount too large"))?;

    let secret = keys::identity_secret(mnemonic, bip39_passphrase)?;
    let identity = identity_pubky(&secret);
    let client = DirectClient::bind(secret).await?;

    let mut offers = HashMap::new();
    let mut edges = vec![];
    // Candidates are usually the user's contacts, and most of them run no provider: ask them all at
    // once and give each a short window to answer.
    let mut probes = tokio::task::JoinSet::new();
    // In the caller's order, so the cap keeps configured providers listed first.
    let mut seen = std::collections::HashSet::new();
    let candidates: Vec<String> = request
        .providers
        .iter()
        .map(|p| bare_pubky(p).to_string())
        .filter(|p| seen.insert(p.clone()))
        .take(MAX_CANDIDATES)
        .collect();
    for provider in candidates {
        let client = client.clone();
        probes.spawn(async move {
            let offer = tokio::time::timeout(OFFER_TIMEOUT, fetch_offer(&client, &provider)).await;
            (provider, offer)
        });
    }
    while let Some((provider, offer)) = next_joined(&mut probes, "offer probe").await {
        match offer {
            Ok(Ok(offer)) if bare_pubky(&offer.provider_pkarr) != provider => {
                log::warn!("pubky swaps: {provider} answered with another provider's offer")
            }
            Ok(Ok(offer)) if !negotiates_signed(&offer) => {
                log::warn!("pubky swaps: {provider} does not sign its quotes; skipping it")
            }
            Ok(Ok(offer)) if offer.network.to_bitcoin_network() == network => {
                edges.extend(router::edges_from_offer(&offer));
                offers.insert(offer.provider_pkarr.clone(), offer);
            }
            Ok(Ok(_)) => log::warn!("pubky swaps: provider {provider} is on another network"),
            Ok(Err(e)) => log::debug!("pubky swaps: no offer from {provider}: {e}"),
            Err(_) => log::debug!("pubky swaps: {provider} did not answer in time"),
        }
    }
    let ranked = router::rank_reverse_edges(
        edges,
        &onchain.method_id,
        lock_sat,
        lightning_spendable_sat,
        policy(network).max_fee_bps,
        request.mode.map(|mode| (mode, amount)),
        |edge| {
            offers.get(&edge.provider_pubky).map(|offer| {
                swap_eta_s(policy(network).effective_confirmations(offer.required_confirmations))
            })
        },
    );
    // A quote request tells the provider the amount, so `MostPrivate` asks one provider at a
    // time and stops at the first usable quote (router-modes Section 4.3); the other modes ask
    // every ranked provider and take the quote the Paykit Router ranks first.
    let (asked, usable) = pick_quote(ranked.len(), request.mode, now_ms, |i| {
        let (client, identity, edge) = (&client, &identity, &ranked[i]);
        let offer = offers.get(&edge.provider_pubky);
        async move {
            let offer = offer?;
            Some(
                match quote_edge(client, identity, offer, lock_sat, network).await {
                    Ok(signed) if signed.quote.total_sat <= lightning_spendable_sat => {
                        let eta_s = swap_eta_s(
                            policy(network)
                                .effective_confirmations(signed.quote.required_confirmations),
                        );
                        let until = signed.quote.valid_until_unix;
                        Some(((signed, edge.provider_pubky.clone()), eta_s, until))
                    }
                    Ok(_) => None,
                    Err(e) => {
                        log::warn!("pubky swaps: no quote from {}: {e}", edge.provider_pubky);
                        None
                    }
                },
            )
        }
    })
    .await;
    // Closing can take a while, and the quotes' margin would run down meanwhile.
    tokio::spawn(client.close());

    let mut quotes = quotes_to_add_to(started)?;
    let now = now_unix();
    quotes.retain(|_, cached| !cached.quote.is_expired(now));
    let mut routes = vec![];
    for ((signed, provider), eta_s) in usable {
        let quote = signed.quote.clone();
        let route = PubkySwapRouteQuote {
            provider_pubky: provider,
            // The wallet's own id for this route: two providers may pick the same quote id.
            quote_id: Uuid::new_v4().to_string(),
            endpoint: onchain.clone(),
            delivered_sat: amount,
            lock_sat,
            debit_sat: quote.total_sat,
            service_fee_sat: quote.service_fee_sat,
            provider_onchain_fee_sat: quote.onchain_fee_sat,
            claim_fee_sat,
            total_fee_sat: quote.total_sat.saturating_sub(amount),
            atomicity: "hash".into(),
            valid_until_unix: quote.valid_until_unix,
            providers_quoted: asked,
        };
        quotes.insert(
            route.quote_id.clone(),
            CachedQuote {
                route: route.clone(),
                quote,
                network,
                request: signed.request,
                signed: signed.signed,
                delegated_signer: signed.delegated_signer,
                takes_wake: signed.takes_wake,
            },
        );
        routes.push((route, eta_s));
    }
    Ok(routes)
}

/// The quotes `commit_route` takes, for the quotes of a route that `started` before any wipe.
fn quotes_to_add_to(
    started: WipeCount,
) -> Result<MutexGuard<'static, HashMap<String, CachedQuote>>, PubkySwapError> {
    let quotes = lock_or_recover(&QUOTES, QUOTES_LOCK);
    started.check()?;
    Ok(quotes)
}

/// Seconds of validity a quote must have left to count, so the wallet can still commit to it:
/// the margin `paykit-router` keeps for a service leg's quote.
const QUOTE_FRESHNESS_S: u64 = 5;

/// Whether a quote valid until `valid_until_unix` (0: no expiry) still has the margin left at
/// `now_ms`, in milliseconds since the Unix epoch.
fn fresh(valid_until_unix: u64, now_ms: u64) -> bool {
    valid_until_unix == 0
        || valid_until_unix.saturating_mul(1_000)
            >= now_ms.saturating_add(QUOTE_FRESHNESS_S * 1_000)
}

/// Expected seconds for a swap to settle: the lockup's confirmations, then the claim's.
fn swap_eta_s(lockup_confirmations: u32) -> u64 {
    u64::from(lockup_confirmations)
        .saturating_add(1)
        .saturating_mul(BITCOIN_CONFIRMATION_S)
}

/// Ask for quotes `0..count` in order. `quote(i)` is
/// `None` when candidate `i` could not be asked, `Some(None)` when it gave no usable quote, and
/// otherwise the route with its expected seconds and `valid_until_unix`. A quote counts only while
/// it is [`fresh`] at `now_ms()`. `MostPrivate` asks one at a time and stops at the first quote
/// fresh when it answers, which it keeps (router-modes Section 4.3); the other modes ask every
/// candidate and keep the quotes still fresh once all have answered. Returns how many were asked,
/// and the usable quotes, each route with its expected seconds, in the order they were asked.
async fn pick_quote<T, F, Fut>(
    count: usize,
    mode: Option<PaykitRouteMode>,
    now_ms: impl Fn() -> u64,
    mut quote: F,
) -> (u32, Vec<(T, u64)>)
where
    F: FnMut(usize) -> Fut,
    Fut: std::future::Future<Output = Option<Option<(T, u64, u64)>>>,
{
    let one_at_a_time = mode == Some(PaykitRouteMode::MostPrivate);
    let mut asked = 0u32;
    let mut usable = vec![];
    for i in 0..count {
        let Some(answer) = quote(i).await else {
            continue;
        };
        asked = asked.saturating_add(1);
        if one_at_a_time {
            // Judged once, so the quote that ends the search is the one returned.
            let now = now_ms();
            usable.extend(answer.filter(|(_, _, until)| fresh(*until, now)));
            if !usable.is_empty() {
                break;
            }
        } else {
            usable.extend(answer);
        }
    }
    if !one_at_a_time {
        // Asking a provider can take a while, so an earlier quote may have gone stale meanwhile.
        let now = now_ms();
        usable.retain(|(_, _, until)| fresh(*until, now));
    }
    let usable = usable
        .into_iter()
        .map(|(route, eta_s, _)| (route, eta_s))
        .collect();
    (asked, usable)
}

fn is_pending(reply: &Result<(SwapMessage, CapMessage), PubkySwapError>) -> bool {
    matches!(reply, Ok((SwapMessage::Reject(reject), _)) if reject.code.as_deref() == Some("pending"))
}

/// Commit to a signed quote (`paykit-cap.commit`) and return the acceptance from the signed
/// contract, with that contract. The quote is checked again first, and the contract must be
/// signed by the same keys, over this commit.
#[allow(clippy::too_many_arguments)]
async fn signed_commit(
    client: &DirectClient,
    identity: &str,
    provider: &str,
    quote_request: &QuoteRequest,
    signed: SignedQuote,
    delegated_signer: Option<String>,
    request: SwapRequest,
) -> Result<(SwapAccept, ContractReply), PubkySwapError> {
    let quote_id = request.quote_id;
    let mut session = CapSession::new(client, identity, provider)?;
    session.allow_delegated_signer(delegated_signer);
    session.remember_quote(quote_request, signed)?;
    let mut reply = session.ask(&SwapMessage::SwapRequest(request)).await;
    // `pending` means the provider is still admitting it, never a decline: keep asking until it
    // accepts or refuses. Past the deadline the wallet gives up without paying anything.
    let deadline = tokio::time::Instant::now() + PENDING_TIMEOUT;
    while is_pending(&reply) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(PENDING_POLL).await;
        let status = SwapMessage::SwapStatusRequest(SwapStatusRequest {
            request_id: Some(Uuid::new_v4()),
            swap_id: None,
            quote_id: Some(quote_id),
        });
        reply = session.ask(&status).await;
    }
    match reply? {
        (SwapMessage::SwapAccept(accept), CapMessage::Contract(contract)) => Ok((accept, contract)),
        (SwapMessage::SwapStatusSnapshot(snapshot), CapMessage::Status(status)) => {
            // A status the session checked carries the contract signed over this commit.
            let contract = status
                .contract
                .ok_or_else(|| PubkySwapError::validation("status without a signed contract"))?;
            Ok((snapshot.accept, contract))
        }
        (SwapMessage::Reject(reject), _) => Err(refused(reject)),
        (other, _) => Err(unexpected("SwapAccept", &other)),
    }
}

fn decode_hold_invoice(invoice: &str) -> Result<DecodedHoldInvoice, PubkySwapError> {
    let invoice = lightning_invoice::Bolt11Invoice::from_str(invoice)
        .map_err(|e| PubkySwapError::validation(format!("hold invoice: {e}")))?;
    let amount_msat = invoice.amount_milli_satoshis();
    let expires_at = invoice
        .expires_at()
        .map(|d| d.as_secs())
        .unwrap_or_default();
    Ok(DecodedHoldInvoice {
        payment_hash: *invoice.payment_hash().as_ref(),
        amount_msat: amount_msat.unwrap_or_default(),
        amount_is_explicit: amount_msat.is_some(),
        expires_at_unix: expires_at,
    })
}

/// An Electrum client whose reads time out, so a connection that dies silently cannot hold a swap.
pub(super) fn electrum(url: &str) -> Result<ElectrumClient, PubkySwapError> {
    electrum_with_retries(url, 1)
}

pub(super) fn electrum_with_retries(
    url: &str,
    retries: u8,
) -> Result<ElectrumClient, PubkySwapError> {
    let config = ConfigBuilder::new()
        .timeout(Some(ELECTRUM_TIMEOUT))
        .retry(retries)
        .build();
    Ok(ElectrumClient::from_config(url, config)?)
}

pub(super) fn chain_tip(electrum_url: &str) -> Result<u32, PubkySwapError> {
    let client = electrum(electrum_url)?;
    u32::try_from(client.block_headers_subscribe()?.height).map_err(PubkySwapError::chain)
}

/// Commit to a routed quote. Returns the hold invoice the wallet pays over Lightning; nothing
/// is funded before that payment.
pub async fn commit_route(
    quote_id: String,
    electrum_url: String,
    mnemonic: String,
    bip39_passphrase: Option<String>,
    started: WipeCount,
) -> Result<PubkySwapRoutePayment, PubkySwapError> {
    let cached = lock_or_recover(&QUOTES, QUOTES_LOCK)
        .get(&quote_id)
        .cloned()
        .ok_or_else(|| PubkySwapError::NotFound {
            error_details: format!("quote {quote_id}"),
        })?;
    let CachedQuote {
        route,
        quote,
        network,
        request: quote_request,
        signed,
        delegated_signer,
        takes_wake,
    } = cached;
    if network == bitcoin::Network::Bitcoin {
        return Err(PubkySwapError::invalid(
            "Swap routes are not available on mainnet yet.",
        ));
    }
    if quote.is_expired(now_unix()) {
        return Err(PubkySwapError::Refused {
            code: "quote_expired".into(),
            reason: "The quote expired. Route the payment again.".into(),
        });
    }
    let passphrase = bip39_passphrase.as_deref();
    let secret = keys::identity_secret(&mnemonic, passphrase)?;
    let index = keys::new_index();
    let swap_keys = keys::swap_keys(&mnemonic, passphrase, &index)?;
    let request = SwapRequest {
        script_type: SwapScript::P2wsh,
        quote_id: quote.quote_id,
        client_pkarr: identity_pubky(&secret),
        direction: SwapDirection::Reverse,
        payment_hash_hex: hex::encode(swap_keys.payment_hash),
        client_claim_pubkey_hex: Some(swap_keys.claim_pubkey.to_string()),
        client_refund_pubkey_hex: None,
        invoice: None,
        owner_ref: Some(keys::owner_ref(&index)),
    };

    let client = DirectClient::bind(secret).await?;
    let committed = signed_commit(
        &client,
        &identity_pubky(&secret),
        &route.provider_pubky,
        &quote_request,
        signed,
        delegated_signer,
        request,
    )
    .await;
    client.close().await;
    let (accept, contract) = committed?;
    // `advance` watches and spends only the P2WSH contract the request asked for.
    if accept.script_type != SwapScript::P2wsh {
        return Err(PubkySwapError::validation(format!(
            "the provider answered with a {:?} contract, not P2WSH",
            accept.script_type
        )));
    }

    let tip = {
        let url = electrum_url.clone();
        run_blocking("chain tip", move || chain_tip(&url), PubkySwapError::chain).await?
    };
    let policy = policy(network);
    validate_accept(&accept, &quote, Some(tip), &policy).map_err(PubkySwapError::validation)?;
    let htlc_spk = verify_contract(
        &accept,
        SwapDirection::Reverse,
        &swap_keys.payment_hash,
        &swap_keys.claim_pubkey,
        network,
    )
    .map_err(PubkySwapError::validation)?;
    let invoice = accept
        .invoice
        .clone()
        .ok_or_else(|| PubkySwapError::validation("the contract has no hold invoice"))?;
    validate_hold_invoice(
        &decode_hold_invoice(&invoice)?,
        &quote,
        &swap_keys.payment_hash,
        now_unix(),
        &policy,
    )
    .map_err(PubkySwapError::validation)?;
    let htlc_address = Address::from_script(&htlc_spk, network)
        .map_err(PubkySwapError::validation)?
        .to_string();

    let record = SwapRecord {
        swap_id: accept.swap_id.to_string(),
        key_index: hex::encode(index),
        provider_pubky: route.provider_pubky.clone(),
        network,
        electrum_url,
        required_confirmations: quote.required_confirmations,
        quote: Some(quote),
        accept: accept.clone(),
        destination_address: route.endpoint.value.trim().to_string(),
        delivered_sat: route.delivered_sat,
        claim_fee_sat: route.claim_fee_sat,
        claim_txid: None,
        claim_tx_hex: None,
        claim_published: false,
        claim_seen: false,
        claim_listed: false,
        contract: Some(contract),
        takes_wake,
        created_at_unix: now_unix(),
    };
    store::create(&record, started)?;
    finish_commit(&quote_id, &record.swap_id, started)?;

    Ok(PubkySwapRoutePayment {
        swap_id: record.swap_id,
        invoice,
        debit_sat: route.debit_sat,
        delivered_sat: route.delivered_sat,
        destination_address: record.destination_address.clone(),
        htlc_address,
        timeout_block_height: accept.timeout_block_height,
        provider_takes_wake: takes_wake,
    })
}

/// Forgets the quote of a saved swap. Fails when a wipe has deleted the swap since, so the app gets
/// no invoice to pay for a swap it could not claim.
fn finish_commit(quote_id: &str, swap_id: &str, started: WipeCount) -> Result<(), PubkySwapError> {
    // A wipe holds this lock to its end, so none is halfway here.
    let mut quotes = lock_or_recover(&QUOTES, QUOTES_LOCK);
    quotes.remove(quote_id);
    store::check_kept(swap_id, started)
}

/// The `SwapWakeCapability` for `swap_id`, refused here when the provider would refuse it. Its
/// errors never contain the token.
fn wake_capability(
    swap_id: Uuid,
    gateway_url: String,
    token: String,
    expires_at: u64,
    now: u64,
) -> Result<SwapMessage, PubkySwapError> {
    if gateway_url.trim().is_empty() {
        return Err(PubkySwapError::invalid("the gateway url is empty"));
    }
    if !token.starts_with("wkg_")
        || token.len() > WAKE_TOKEN_MAX_LEN
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(PubkySwapError::invalid("not a wake grant token"));
    }
    if expires_at <= now {
        return Err(PubkySwapError::invalid("the wake grant has expired"));
    }
    Ok(SwapMessage::SwapWakeCapability(SwapWakeCapability {
        request_id: Some(Uuid::new_v4()),
        swap_id,
        capability: WakeCapability {
            v: WAKE_CAPABILITY_VERSION,
            gateway: gateway_url,
            topics: vec![SWAP_WAKE_TOPIC.to_string()],
            token,
            expires_at,
        },
    }))
}

/// Hand the provider of one of this wallet's swaps a wake grant, so it wakes the wallet through
/// the gateway when the lockup can be claimed. Returns whether the provider already sees the swap
/// as claimable: then no wake comes. The token is kept out of the record, logs and errors.
pub async fn send_wake_capability(
    swap_id: String,
    gateway_url: String,
    token: String,
    expires_at: u64,
    mnemonic: String,
    bip39_passphrase: Option<String>,
) -> Result<bool, PubkySwapError> {
    let record = store::load(&swap_id)?;
    // A provider without `swap-wake-v1` cannot parse the message and never answers.
    if !record.takes_wake {
        return Err(PubkySwapError::invalid(
            "this swap's provider does not take a wake capability",
        ));
    }
    let swap_id = record.accept.swap_id;
    let sent = async {
        let message = wake_capability(swap_id, gateway_url, token.clone(), expires_at, now_unix())?;
        let secret = keys::identity_secret(&mnemonic, bip39_passphrase.as_deref())?;
        let client = DirectClient::bind(secret).await?;
        let reply = client.request(&record.provider_pubky, &message).await;
        client.close().await;
        snapshot_claimable(reply?, swap_id)
    };
    sent.await.map_err(|e| e.redact(&token))
}

/// The provider's answer to a wake capability: the swap's snapshot, whose `claimable` is a hint
/// only. `advance` still checks the lockup on the wallet's own chain view.
fn snapshot_claimable(reply: SwapMessage, swap_id: Uuid) -> Result<bool, PubkySwapError> {
    match reply {
        SwapMessage::SwapStatusSnapshot(snapshot) if snapshot.accept.swap_id == swap_id => {
            Ok(snapshot.claimable)
        }
        SwapMessage::SwapStatusSnapshot(_) => Err(PubkySwapError::validation(
            "the provider answered with another swap's status",
        )),
        SwapMessage::Reject(reject) => Err(refused(reject)),
        // Not `unexpected`: a reply's contents could echo the token.
        _ => Err(PubkySwapError::transport(
            "expected the swap's status for its wake capability",
        )),
    }
}

fn status_of(
    record: &SwapRecord,
    keys: &keys::SwapKeys,
    state: PubkySwapRouteState,
) -> PubkySwapRouteStatus {
    PubkySwapRouteStatus {
        swap_id: record.swap_id.clone(),
        state,
        provider_pubky: record.provider_pubky.clone(),
        delivered_sat: record.delivered_sat,
        destination_address: record.destination_address.clone(),
        payment_hash_hex: hex::encode(keys.payment_hash),
    }
}

/// Find the provider's lockup and, once it has its confirmations, claim it straight to the
/// contact's address. Call again until it reports `Claimed`: until the claim confirms, each call
/// checks it is still in the mempool and broadcasts it again if it dropped out.
///
/// A wallet wipe meanwhile does not stop the claim: it still goes out once, and nothing is saved.
fn advance_blocking(
    mut record: SwapRecord,
    started: WipeCount,
    mnemonic: &str,
    passphrase: Option<&str>,
) -> Result<PubkySwapRouteStatus, PubkySwapError> {
    let keys = record_keys(&record, mnemonic, passphrase)?;
    let provider = record
        .accept
        .provider_pubkey_hex
        .parse()
        .map_err(PubkySwapError::validation)?;
    let timeout = record.accept.timeout_block_height;
    let redeem_script =
        build_htlc_script(&keys.payment_hash, &keys.claim_pubkey, &provider, timeout);
    let htlc_spk = ScriptBuf::new_p2wsh(&redeem_script.wscript_hash());
    let destination = parse_address(&record.destination_address, record.network)?.script_pubkey();
    let contract = claim::Contract {
        htlc_spk: &htlc_spk,
        lock_sat: record.accept.onchain_amount_sat,
        payment_hash: &keys.payment_hash,
        timeout,
        required_confirmations: policy(record.network)
            .effective_confirmations(record.required_confirmations),
    };

    let electrum = electrum(&record.electrum_url)?;
    let tip = electrum.block_headers_subscribe()?.height as u32;
    let mut history = vec![];
    for item in electrum.script_get_history(&htlc_spk)? {
        history.push((item.height, electrum.transaction_get(&item.tx_hash)?));
    }

    let saved = record.claim_txid.as_ref().map(|_| claim::SavedClaim {
        published: record.claim_published,
    });
    let required = contract.required_confirmations;
    let state = match claim::next_step(&contract, saved, record.claim_listed, tip, &history) {
        claim::Step::Report(state) => state,
        claim::Step::Claimed { txid, state } => {
            if record.claim_txid.as_deref() != Some(txid.as_str()) || !record.claim_seen {
                record.claim_txid = Some(txid);
                record.claim_published = true;
                record.claim_seen = true;
                started.or_wiped(store::save(&record, started))?;
            }
            state
        }
        claim::Step::Rebroadcast {
            outpoint,
            confirmations,
        } => {
            match record.claim_tx_hex.clone() {
                // The saved claim spends the lockup found now. A lockup the provider replaced
                // after a reorganization has another outpoint, so the claim is built again.
                Some(claim) if claim_spends(&claim, outpoint) => {
                    publish_claim(&mut record, &claim, started)?
                }
                Some(_) => claim_lockup(
                    &mut record,
                    outpoint,
                    &redeem_script,
                    &destination,
                    &keys,
                    started,
                )?,
                // A restored swap whose claim the provider listed holds no claim of its own. Its
                // preimage may be public, so a claim of our own goes out whatever the window.
                None => claim_lockup(
                    &mut record,
                    outpoint,
                    &redeem_script,
                    &destination,
                    &keys,
                    started,
                )?,
            }
            claim_state(&record, confirmations, required)
        }
        claim::Step::Claim {
            outpoint,
            confirmations,
        } => {
            claim_lockup(
                &mut record,
                outpoint,
                &redeem_script,
                &destination,
                &keys,
                started,
            )?;
            claim_state(&record, confirmations, required)
        }
    };
    Ok(status_of(&record, &keys, state))
}

/// Whether the saved claim spends `outpoint`. An unreadable one does not.
fn claim_spends(claim_hex: &str, outpoint: OutPoint) -> bool {
    bitcoin::consensus::encode::deserialize_hex::<bitcoin::Transaction>(claim_hex).is_ok_and(
        |claim| {
            claim
                .input
                .iter()
                .any(|input| input.previous_output == outpoint)
        },
    )
}

/// `ClaimBroadcast` once a server took the claim; until then the lockup is still waiting on it.
fn claim_state(record: &SwapRecord, confirmations: u32, required: u32) -> PubkySwapRouteState {
    match (&record.claim_txid, record.claim_seen) {
        (Some(txid), true) => PubkySwapRouteState::ClaimBroadcast { txid: txid.clone() },
        _ => PubkySwapRouteState::AwaitingLockup {
            confirmations,
            required,
        },
    }
}

/// Build the claim of `outpoint` to the contact, save it, then broadcast it.
fn claim_lockup(
    record: &mut SwapRecord,
    outpoint: OutPoint,
    redeem_script: &ScriptBuf,
    destination: &ScriptBuf,
    keys: &keys::SwapKeys,
    started: WipeCount,
) -> Result<(), PubkySwapError> {
    let claim = build_claim_tx(
        outpoint,
        record.accept.onchain_amount_sat,
        redeem_script,
        destination.clone(),
        record.claim_fee_sat,
        keys.preimage,
        &keys.claim_key,
    )
    .map_err(PubkySwapError::chain)?;
    let txid = claim.compute_txid().to_string();
    let claim = bitcoin::consensus::encode::serialize_hex(&claim);
    // Saved before the broadcast, so a restart in between finds and sends the same claim.
    record.claim_txid = Some(txid);
    record.claim_tx_hex = Some(claim.clone());
    started.or_wiped(store::save(record, started))?;
    publish_claim(record, &claim, started)
}

/// Send a saved claim. It is recorded as published before it goes out: once a broadcast was
/// attempted its preimage may have left the wallet, even if the reply is lost. Only an explicit
/// refusal of the first attempt marks it private again, and a failure is only logged, so the app
/// keeps polling and the next call sends it again.
fn publish_claim(
    record: &mut SwapRecord,
    claim: &str,
    started: WipeCount,
) -> Result<(), PubkySwapError> {
    let claim = bitcoin::consensus::encode::deserialize_hex::<bitcoin::Transaction>(claim)
        .map_err(PubkySwapError::storage)?;
    // No automatic resend: a refusal must answer the one attempt this call made, not a retry that
    // hides an earlier attempt whose reply was lost.
    let sender = match electrum_with_retries(&record.electrum_url, 0) {
        Ok(sender) => sender,
        Err(e) => {
            log::warn!("pubky swaps: no Electrum connection for the claim, retrying: {e}");
            return Ok(());
        }
    };
    // Only a refusal of the very first attempt proves the preimage never left: an earlier attempt
    // may have reached the server even if its reply was lost.
    let first_attempt = !record.claim_published;
    if first_attempt {
        record.claim_published = true;
        started.or_wiped(store::save(record, started))?;
    }
    match sender.transaction_broadcast(&claim) {
        Ok(_) if !record.claim_seen => {
            record.claim_seen = true;
            started.or_wiped(store::save(record, started))
        }
        Ok(_) => Ok(()),
        Err(e) => {
            log::warn!("pubky swaps: claim broadcast failed, retrying on the next advance: {e}");
            if first_attempt && is_refusal(&e) {
                record.claim_published = false;
                started.or_wiped(store::save(record, started))?;
            }
            Ok(())
        }
    }
}

/// Whether the server answered and refused, rather than the reply being lost. Only a bare server
/// error counts, from a client that sends once.
pub(super) fn is_refusal(error: &electrum_client::Error) -> bool {
    matches!(error, electrum_client::Error::Protocol(_))
}

/// One advance at a time per swap, so two overlapping calls cannot save a stale record over the
/// claim, while a slow call for one swap does not hold up the others.
///
/// Both the map and each swap's lock are taken over after a panic (`lock_or_recover`). A swap's
/// lock guards no data: the holder works on a record it loaded from disk under the lock, and the
/// store replaces a record's file whole. A holder that panicked has stopped, so the next one runs
/// alone and starts from the last record saved, as it would after the app was killed at that
/// point. Refusing the lock instead would stop the swap's claim until the app restarts.
static ADVANCING: Lazy<Mutex<HashMap<String, std::sync::Arc<Mutex<()>>>>> =
    Lazy::new(Default::default);
pub(super) const ADVANCING_LOCK: &str = "pubky swaps advance";

pub(super) fn advancing_lock(swap_id: &str) -> std::sync::Arc<Mutex<()>> {
    lock_or_recover(&ADVANCING, "pubky swaps advance list")
        .entry(swap_id.to_string())
        .or_default()
        .clone()
}

/// Deletes the swaps on file and forgets the quotes and swap ids kept in memory, for a wallet wipe.
/// Unfinished swaps go too: only a restore from the seed claims them, while their provider still
/// lists the index of their keys.
pub(crate) fn wipe() -> Result<(), PubkySwapError> {
    // Held until the store has counted the wipe, so no quote of the old wallet is added after it.
    let mut quotes = lock_or_recover(&QUOTES, QUOTES_LOCK);
    quotes.clear();
    // A lock an advance still holds stays, so a later advance of that swap waits for it.
    lock_or_recover(&ADVANCING, "pubky swaps advance list")
        .retain(|_, lock| std::sync::Arc::strong_count(lock) > 1);
    store::wipe()
}

/// The next task of `tasks` that finished with a value, or `None` once all are done. A task that
/// panicked or was cancelled is logged and skipped, so it never fails the caller.
async fn next_joined<T: 'static>(tasks: &mut tokio::task::JoinSet<T>, what: &str) -> Option<T> {
    loop {
        match tasks.join_next().await? {
            Ok(value) => return Some(value),
            Err(error) => log::warn!(
                "pubky swaps: {what} task failed: {}",
                join_error_message(error)
            ),
        }
    }
}

/// A swap on record whose claim the provider lists, and whose payment the wallet's node now
/// shows settled, has a public preimage: mark it so `advance` claims past the window too. A
/// restore that ran while the payment was in flight wrote the record without it.
fn promote_listed_claim(
    snapshot: &SwapStatusSnapshot,
    wallet: &Restoring,
    started: WipeCount,
) -> Result<(), PubkySwapError> {
    let hash = snapshot.payment_hash_hex.to_lowercase();
    let settled = wallet
        .paid
        .get(&hash)
        .is_some_and(|payment| payment.settled);
    if snapshot.claim_observed_txid_hex.is_none() || !settled {
        return Ok(());
    }
    let swap_id = snapshot.accept.swap_id.to_string();
    let lock = advancing_lock(&swap_id);
    let _advancing = lock_or_recover(&lock, ADVANCING_LOCK);
    let mut record = store::load(&swap_id)?;
    // The listed hash must be the record's own, derived from the wallet's keys.
    if record.claim_listed
        || record_payment_hash(&record, wallet.mnemonic, wallet.passphrase)? != hash
    {
        return Ok(());
    }
    record.claim_listed = true;
    store::save(&record, started)
}

/// Rebuild the records of reverse swaps this wallet started, for a wallet restored from its seed:
/// each provider that advertises `swap-list-v1` lists the swaps it holds for the wallet's swap
/// identity, the wallet derives each swap's keys from the index in its `owner_ref`, and checks
/// them against the listed contract before writing a record.
///
/// The listing is the provider's word, so a record is written only for a swap whose hash the
/// wallet's own Lightning node paid (`sent_payments`), whose lockup is no smaller than that payment
/// less the policy's most fees, and whose hash no other record holds. Finished swaps, other
/// wallets' swaps and contracts that do not match get no record. The contact's address is not in
/// the listing, so a restored swap claims to `payout_address`, the wallet's own.
#[allow(clippy::too_many_arguments)]
pub async fn restore_swaps(
    providers: Vec<String>,
    sent_payments: Vec<PubkySwapSentPayment>,
    electrum_url: String,
    payout_address: String,
    fee_rate_sat_vb: u64,
    network: bitcoin::Network,
    mnemonic: String,
    bip39_passphrase: Option<String>,
    started: WipeCount,
) -> Result<PubkySwapRestoreReport, PubkySwapError> {
    let payout_address = payout_address.trim().to_string();
    let payout = parse_address(&payout_address, network)?.script_pubkey();
    let claim_fee_sat = claim_fee(&payout, fee_rate_sat_vb)?;
    let secret = keys::identity_secret(&mnemonic, bip39_passphrase.as_deref())?;
    let client = DirectClient::bind(secret).await?;

    // Providers are asked at once, as an older one never answers a list request and each costs a
    // request timeout.
    // Providers past the cap, and any whose list task fails, are reported incomplete so the app
    // restores them in a later call.
    let mut seen = std::collections::HashSet::new();
    let unique: Vec<String> = providers
        .iter()
        .map(|p| bare_pubky(p).to_string())
        .filter(|p| seen.insert(p.clone()))
        .collect();
    let mut report = PubkySwapRestoreReport::default();
    let mut pending: std::collections::HashSet<String> =
        unique.iter().take(MAX_CANDIDATES).cloned().collect();
    report
        .incomplete_providers
        .extend(unique.iter().skip(MAX_CANDIDATES).cloned());
    let mut lists = tokio::task::JoinSet::new();
    for provider in pending.iter().cloned() {
        let client = client.clone();
        lists.spawn(async move {
            let listing = provider_swaps(&client, &provider).await;
            (provider, listing)
        });
    }
    let mut listings = vec![];
    // A provider whose task panicked stays in `pending`, and so is reported incomplete.
    while let Some((provider, listing)) = next_joined(&mut lists, "swap list").await {
        pending.remove(&provider);
        if !listing.complete {
            report.incomplete_providers.push(provider.clone());
        }
        listings.push((provider, listing.snapshots));
    }
    report.incomplete_providers.extend(pending);
    client.close().await;

    let paid: HashMap<String, PubkySwapSentPayment> = sent_payments
        .into_iter()
        .map(|p| (p.payment_hash_hex.to_lowercase(), p))
        .collect();
    // One record per hash: a second listing of the same swap under a new id gets none.
    let mut hashes = std::collections::HashSet::new();
    for record in store::list()? {
        if let Ok(hash) = record_payment_hash(&record, &mnemonic, bip39_passphrase.as_deref()) {
            hashes.insert(hash);
        }
    }
    let wallet = Restoring {
        electrum_url: &electrum_url,
        payout_address: &payout_address,
        claim_fee_sat,
        network,
        mnemonic: &mnemonic,
        passphrase: bip39_passphrase.as_deref(),
        paid: &paid,
    };
    for (provider, snapshots) in listings {
        for snapshot in snapshots {
            let swap_id = snapshot.accept.swap_id.to_string();
            match store::load(&swap_id) {
                Ok(_) => {
                    if let Err(e) = promote_listed_claim(&snapshot, &wallet, started) {
                        log::warn!("pubky swaps: could not update swap {swap_id}: {e}");
                    }
                    report.known.push(swap_id);
                    continue;
                }
                Err(PubkySwapError::NotFound { .. }) => {}
                Err(e) => {
                    log::warn!("pubky swaps: could not read swap {swap_id}, not restoring it: {e}");
                    continue;
                }
            }
            if snapshot.state.is_terminal() {
                report.finished.push(swap_id);
                continue;
            }
            let Some(record) = restored_record(&snapshot, &provider, &wallet) else {
                continue;
            };
            if !hashes.insert(snapshot.payment_hash_hex.to_lowercase()) {
                log::warn!("pubky swaps: {provider} listed hash of swap {swap_id} twice");
                continue;
            }
            // One swap that cannot be saved must not cost the user the others.
            if let Err(e) = store::create(&record, started) {
                log::warn!("pubky swaps: could not save restored swap {swap_id}: {e}");
                continue;
            }
            report.restored.push(swap_id);
        }
    }
    Ok(report)
}

fn record_payment_hash(
    record: &SwapRecord,
    mnemonic: &str,
    passphrase: Option<&str>,
) -> Result<String, PubkySwapError> {
    Ok(hex::encode(
        record_keys(record, mnemonic, passphrase)?.payment_hash,
    ))
}

/// The keys of `record`, from the seed and the record's key index.
fn record_keys(
    record: &SwapRecord,
    mnemonic: &str,
    passphrase: Option<&str>,
) -> Result<keys::SwapKeys, PubkySwapError> {
    let index: [u8; 32] = hex::decode(&record.key_index)
        .ok()
        .and_then(|index| index.try_into().ok())
        .ok_or_else(|| PubkySwapError::storage("invalid key index"))?;
    keys::swap_keys(mnemonic, passphrase, &index)
}

/// A provider's list of this wallet's swaps, and whether it was read to the end.
struct Listing {
    snapshots: Vec<SwapStatusSnapshot>,
    complete: bool,
}

/// The swaps a provider that advertises `swap-list-v1` lists for this wallet's identity.
async fn provider_swaps(client: &DirectClient, provider: &str) -> Listing {
    let offer = tokio::time::timeout(OFFER_TIMEOUT, fetch_offer(client, provider)).await;
    match offer {
        Ok(Ok(offer)) if offer.features.iter().any(|f| f == SWAP_LIST_FEATURE) => {
            list_swaps(client, provider).await
        }
        Ok(Ok(_)) => {
            log::debug!("pubky swaps: {provider} cannot list swaps");
            Listing {
                snapshots: vec![],
                complete: true,
            }
        }
        Ok(Err(e)) => {
            log::warn!("pubky swaps: no offer from {provider}: {e}");
            Listing {
                snapshots: vec![],
                complete: false,
            }
        }
        Err(_) => {
            log::warn!("pubky swaps: {provider} did not answer in time");
            Listing {
                snapshots: vec![],
                complete: false,
            }
        }
    }
}

/// Every swap a provider lists for this wallet's identity, page by page. A provider that keeps
/// sending cursors stops at [`MAX_LIST_PAGES`] or at a cursor it sent before, so it cannot hold up
/// the restore of the other providers. A page that fails keeps the pages read before it.
async fn list_swaps(client: &DirectClient, provider: &str) -> Listing {
    let mut snapshots = vec![];
    let mut cursor = None;
    let mut cursors_seen = std::collections::HashSet::new();
    for _ in 0..MAX_LIST_PAGES {
        let request = SwapMessage::SwapListRequest(SwapListRequest {
            request_id: Some(Uuid::new_v4()),
            cursor: cursor.take(),
            limit: None,
            active_only: false,
        });
        let page = match client.request(provider, &request).await {
            Ok(SwapMessage::SwapList(page)) => page,
            reply => {
                let error = match reply {
                    Ok(SwapMessage::Reject(reject)) => refused(reject),
                    Ok(other) => unexpected("SwapList", &other),
                    Err(e) => e,
                };
                log::warn!("pubky swaps: swap list from {provider} stopped: {error}");
                return Listing {
                    snapshots,
                    complete: false,
                };
            }
        };
        snapshots.extend(page.snapshots);
        match page.next_cursor {
            Some(next) if cursors_seen.insert(next.clone()) => cursor = Some(next),
            Some(next) => {
                log::warn!("pubky swaps: {provider} sent cursor {next} again; ending its list");
                return Listing {
                    snapshots,
                    complete: false,
                };
            }
            None => {
                return Listing {
                    snapshots,
                    complete: true,
                }
            }
        }
    }
    log::warn!("pubky swaps: {provider} listed more than {MAX_LIST_PAGES} pages; ending its list");
    Listing {
        snapshots,
        complete: false,
    }
}

/// What a restore checks listed swaps against: the wallet's seed, network and payments.
struct Restoring<'a> {
    electrum_url: &'a str,
    payout_address: &'a str,
    claim_fee_sat: u64,
    network: bitcoin::Network,
    mnemonic: &'a str,
    passphrase: Option<&'a str>,
    /// What the wallet's Lightning node paid, by payment hash in lowercase hex.
    paid: &'a HashMap<String, PubkySwapSentPayment>,
}

/// The record for a listed reverse swap on the wallet's network whose keys this wallet derives
/// from its `owner_ref` and whose hash its node paid for at least the lockup plus the most fees
/// the policy allows, or `None`.
fn restored_record(
    snapshot: &SwapStatusSnapshot,
    provider: &str,
    wallet: &Restoring,
) -> Option<SwapRecord> {
    let accept = &snapshot.accept;
    let swap_id = accept.swap_id;
    if accept.direction != SwapDirection::Reverse
        || accept.script_type != SwapScript::P2wsh
        || snapshot.network.to_bitcoin_network() != wallet.network
    {
        return None;
    }
    let index = keys::index_from_owner_ref(snapshot.owner_ref.as_deref()?)?;
    let keys = keys::swap_keys(wallet.mnemonic, wallet.passphrase, &index).ok()?;
    let hash = hex::encode(keys.payment_hash);
    if hash != snapshot.payment_hash_hex.to_lowercase() {
        return None;
    }
    verify_contract(
        accept,
        SwapDirection::Reverse,
        &keys.payment_hash,
        &keys.claim_pubkey,
        wallet.network,
    )
    .ok()?;
    // The listing names the lockup amount, so it is checked against the payment the wallet's own
    // node sent: a smaller lockup would let the provider keep the difference.
    let Some(payment) = wallet.paid.get(&hash) else {
        log::warn!("pubky swaps: no payment for swap {swap_id} from {provider}; not restoring it");
        return None;
    };
    let paid_sat = payment.amount_sat;
    // The least a quote within the fee bound could lock for this payment.
    let min_lock_sat = min_reverse_lockup_sat(
        paid_sat.saturating_mul(1_000),
        policy(wallet.network).max_fee_bps,
    );
    if accept.onchain_amount_sat < min_lock_sat {
        log::warn!(
            "pubky swaps: swap {swap_id} from {provider} locks {} sat for a {paid_sat} sat \
             payment; not restoring it",
            accept.onchain_amount_sat
        );
        return None;
    }
    let delivered_sat = accept
        .onchain_amount_sat
        .checked_sub(wallet.claim_fee_sat)?;
    Some(SwapRecord {
        swap_id: swap_id.to_string(),
        key_index: hex::encode(index),
        provider_pubky: provider.to_string(),
        network: wallet.network,
        electrum_url: wallet.electrum_url.to_string(),
        quote: None,
        required_confirmations: snapshot.required_confirmations,
        accept: accept.clone(),
        destination_address: wallet.payout_address.to_string(),
        delivered_sat,
        claim_fee_sat: wallet.claim_fee_sat,
        // The provider's word that a claim went out is no proof: `advance` finds it in the chain's
        // history by its preimage, or claims again once the lockup has its confirmations.
        claim_txid: None,
        claim_tx_hex: None,
        claim_published: false,
        claim_seen: false,
        // A listed claim counts only once the payment settled: until then the provider has shown
        // nothing, and a claim past the window would hand it the preimage and its refund.
        claim_listed: snapshot.claim_observed_txid_hex.is_some() && payment.settled,
        contract: None,
        // The listing does not say whether the swap was quoted with the claimable hint.
        takes_wake: false,
        created_at_unix: snapshot.created_at_unix,
    })
}

/// The record an advance goes on with, from the one at its call and the one on file now. The two pay
/// alike unless a wipe and a restore came between, as a restored swap pays the wallet: the claim
/// then still pays whom it did at the call, unless the restored swap's own claim may be out already.
/// A provider can list another payment under the same swap id: nothing of the two is joined then.
fn keep_payee(at_call: SwapRecord, latest: SwapRecord) -> SwapRecord {
    let pays_alike = latest.destination_address == at_call.destination_address
        && latest.claim_fee_sat == at_call.claim_fee_sat;
    let same_payment = latest.key_index == at_call.key_index;
    if !same_payment || pays_alike || (latest.claim_published && latest.claim_tx_hex.is_some()) {
        return latest;
    }
    SwapRecord {
        // A claim the restored swap knows of has made the preimage public.
        claim_listed: at_call.claim_listed || latest.claim_listed || latest.claim_published,
        ..at_call
    }
}

/// The swap is read at the call of this function too, not only at the returned future's turn: it
/// may wait for the runtime or for another advance of the swap while a wipe deletes the record, and
/// the claim of a paid swap must still go out.
pub fn advance_swap(
    swap_id: String,
    mnemonic: String,
    bip39_passphrase: Option<String>,
    started: WipeCount,
) -> impl Future<Output = Result<PubkySwapRouteStatus, PubkySwapError>> {
    let at_call = store::load(&swap_id);
    run_blocking(
        "swap advance",
        move || {
            let lock = advancing_lock(&swap_id);
            let _advancing = lock_or_recover(&lock, ADVANCING_LOCK);
            let record = match (store::load(&swap_id), at_call) {
                // Only a wipe deletes a record. What another advance did since is on the chain.
                (Err(PubkySwapError::NotFound { .. }), at_call) => at_call?,
                (Ok(latest), Ok(at_call)) => keep_payee(at_call, latest),
                (latest, _) => latest?,
            };
            advance_blocking(record, started, &mnemonic, bip39_passphrase.as_deref())
        },
        PubkySwapError::chain,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::paykit_route::PaykitAmount;

    const SEED: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    const OTHER_SEED: &str =
        "legal winner thank year wave sausage worth useful legal winner thank yellow";
    const PAYOUT: &str = "bcrt1qdp8zwu9xk08p3dvkz4qyavmfaadkr4lnvwfah2";

    const HOUR_S: u64 = 1_200;

    #[test]
    fn an_address_with_surrounding_spaces_parses() {
        let padded = parse_address(&format!(" {PAYOUT}\n"), bitcoin::Network::Regtest).unwrap();
        assert_eq!(
            padded,
            parse_address(PAYOUT, bitcoin::Network::Regtest).unwrap()
        );
    }

    /// Candidates: no offer, a refused quote and two usable quotes.
    fn answers(i: usize) -> Option<Option<(usize, u64, u64)>> {
        [
            None,
            Some(None),
            Some(Some((2, HOUR_S, 0))),
            Some(Some((3, HOUR_S, 0))),
        ][i]
    }

    #[tokio::test]
    async fn most_private_stops_at_the_first_usable_quote() {
        let private = Some(PaykitRouteMode::MostPrivate);
        let all = pick_quote(4, None, now_ms, |i| async move { answers(i) }).await;
        assert_eq!(all, (3, vec![(2, HOUR_S), (3, HOUR_S)]));
        let first = pick_quote(4, private, now_ms, |i| async move { answers(i) }).await;
        assert_eq!(first, (2, vec![(2, HOUR_S)]));
        let none = pick_quote(2, private, now_ms, |i| async move { answers(i) }).await;
        assert_eq!(none, (1, vec![]));
    }

    #[tokio::test]
    async fn most_private_asks_on_when_its_quote_went_stale() {
        // The first quote expired long ago, so the second provider is asked and picked.
        let stale = |i: usize| async move { Some(Some((i, HOUR_S, if i == 0 { 1 } else { 0 }))) };
        let private = Some(PaykitRouteMode::MostPrivate);
        assert_eq!(
            pick_quote(3, private, now_ms, stale).await,
            (2, vec![(1, HOUR_S)])
        );
        assert_eq!(pick_quote(1, None, now_ms, stale).await, (1, vec![]));
    }

    #[tokio::test]
    async fn most_private_keeps_the_quote_it_stopped_on() {
        // Fresh with exactly the margin left when it answers, stale a millisecond later.
        let clock = std::cell::Cell::new(1_000_000);
        let now = || clock.replace(clock.get() + 1);
        let last_moment = |i: usize| async move { Some(Some((i, HOUR_S, 1_005))) };
        let private = Some(PaykitRouteMode::MostPrivate);
        assert_eq!(
            pick_quote(3, private, now, last_moment).await,
            (1, vec![(0, HOUR_S)])
        );
    }

    #[test]
    fn a_quote_about_to_expire_is_not_usable() {
        assert!(fresh(0, 1_000_000));
        assert!(fresh(1_005, 1_000_000));
        assert!(!fresh(1_005, 1_000_001));
        assert!(!fresh(1_000, 1_000_000));
    }

    fn listed_swap(mnemonic: &str, owner_ref: Option<String>) -> SwapStatusSnapshot {
        let index = owner_ref
            .as_deref()
            .and_then(keys::index_from_owner_ref)
            .unwrap_or([7; 32]);
        let keys = keys::swap_keys(mnemonic, None, &index).unwrap();
        let provider_secret = bitcoin::secp256k1::SecretKey::from_slice(&[9; 32]).unwrap();
        let provider = bitcoin::PublicKey::new(
            provider_secret.public_key(&bitcoin::secp256k1::Secp256k1::new()),
        );
        SwapStatusSnapshot {
            request_id: None,
            accept: swap_common::messages::SwapAccept {
                script_type: SwapScript::P2wsh,
                swap_tree: None,
                quote_id: Uuid::new_v4(),
                swap_id: Uuid::new_v4(),
                direction: SwapDirection::Reverse,
                htlc_script_hex: String::new(),
                htlc_address: String::new(),
                onchain_amount_sat: 20_300,
                timeout_block_height: 1_144,
                provider_pubkey_hex: provider.to_string(),
                invoice: None,
            },
            network: swap_common::NetworkSpec::Regtest,
            state: swap_common::SwapState::LockupConfirmed,
            funding_txid_hex: None,
            funding_vout: None,
            spend_txid_hex: None,
            claim_observed_txid_hex: None,
            required_confirmations: 1,
            updated_at_unix: 0,
            observed_at_unix: 0,
            created_at_unix: 1_000,
            payment_hash_hex: hex::encode(keys.payment_hash),
            owner_ref,
            claimable: false,
        }
    }

    /// Restore as a wallet whose node paid `paid_sat` for the snapshot's hash, still pending.
    fn restore_paid(snapshot: &SwapStatusSnapshot, paid_sat: u64) -> Option<SwapRecord> {
        restore_payment(snapshot, paid_sat, false)
    }

    fn restore_payment(
        snapshot: &SwapStatusSnapshot,
        paid_sat: u64,
        settled: bool,
    ) -> Option<SwapRecord> {
        let paid = HashMap::from([(
            snapshot.payment_hash_hex.clone(),
            PubkySwapSentPayment {
                payment_hash_hex: snapshot.payment_hash_hex.clone(),
                amount_sat: paid_sat,
                settled,
            },
        )]);
        let wallet = Restoring {
            electrum_url: "tcp://127.0.0.1:60001",
            payout_address: PAYOUT,
            claim_fee_sat: 300,
            network: bitcoin::Network::Regtest,
            mnemonic: SEED,
            passphrase: None,
            paid: &paid,
        };
        restored_record(snapshot, "provider", &wallet)
    }

    fn restore(snapshot: &SwapStatusSnapshot) -> Option<SwapRecord> {
        restore_paid(snapshot, 20_500)
    }

    #[test]
    fn restores_a_listed_swap_from_the_index_in_its_owner_ref() {
        let index = keys::new_index();
        let snapshot = listed_swap(SEED, Some(keys::owner_ref(&index)));
        let record = restore(&snapshot).expect("restored");
        assert_eq!(record.key_index, hex::encode(index));
        assert_eq!(record.destination_address, PAYOUT);
        assert_eq!(record.delivered_sat, 20_000);
        assert_eq!(record.required_confirmations, 1);
        assert!(record.quote.is_none() && record.claim_txid.is_none());
    }

    #[test]
    fn a_restored_swaps_status_names_its_hold_payment() {
        let snapshot = listed_swap(SEED, Some(keys::owner_ref(&keys::new_index())));
        let record = restore(&snapshot).expect("restored");
        let keys = record_keys(&record, SEED, None).unwrap();
        let status = status_of(&record, &keys, PubkySwapRouteState::AwaitingPayment);
        assert_eq!(status.payment_hash_hex, snapshot.payment_hash_hex);
    }

    #[test]
    fn skips_swaps_this_wallet_cannot_rebuild() {
        let other_wallets = listed_swap(OTHER_SEED, Some(keys::owner_ref(&keys::new_index())));
        assert!(restore(&other_wallets).is_none());
        assert!(restore(&listed_swap(SEED, None)).is_none());
        assert!(restore(&listed_swap(SEED, Some("someone-else:1".into()))).is_none());
        let mut other_network = listed_swap(SEED, Some(keys::owner_ref(&keys::new_index())));
        other_network.network = swap_common::NetworkSpec::Signet;
        assert!(restore(&other_network).is_none());
    }

    #[test]
    fn restores_only_a_lockup_the_wallet_paid_for() {
        let snapshot = listed_swap(SEED, Some(keys::owner_ref(&keys::new_index())));
        // Locks 20,300 sat; a quote may charge 5% of the lockup in fees.
        assert!(restore_paid(&snapshot, 21_315).is_some());
        assert!(restore_paid(&snapshot, 21_316).is_none());
        let paid = HashMap::new();
        let wallet = Restoring {
            electrum_url: "",
            payout_address: PAYOUT,
            claim_fee_sat: 300,
            network: bitcoin::Network::Regtest,
            mnemonic: SEED,
            passphrase: None,
            paid: &paid,
        };
        assert!(restored_record(&snapshot, "provider", &wallet).is_none());
    }

    #[test]
    fn does_not_take_a_listed_claim_as_published() {
        let mut snapshot = listed_swap(SEED, Some(keys::owner_ref(&keys::new_index())));
        snapshot.claim_observed_txid_hex = Some("ab".repeat(32));
        let record = restore_payment(&snapshot, 20_500, true).expect("restored");
        assert!(record.claim_listed);
        assert!(record.claim_txid.is_none() && !record.claim_published && !record.claim_seen);
    }

    #[test]
    #[serial_test::serial(pubky_swaps_store)]
    fn refuses_a_new_swap_that_reuses_a_saved_swap_id() {
        let dir = std::env::temp_dir().join(format!("pubky-swaps-{}", Uuid::new_v4()));
        store::init(dir.to_str().unwrap()).unwrap();
        let snapshot = listed_swap(SEED, Some(keys::owner_ref(&keys::new_index())));
        let first = restore(&snapshot).expect("restored");
        store::create(&first, store::wipe_count()).unwrap();
        // A provider's acceptance names the swap id, so a later one may reuse an earlier swap's.
        let mut second = first.clone();
        second.key_index = hex::encode(keys::new_index());
        second.destination_address = PAYOUT.to_string();

        assert!(store::create(&second, store::wipe_count()).is_err());
        assert_eq!(
            store::load(&first.swap_id).unwrap().key_index,
            first.key_index
        );
    }

    /// A wallet wipe used to leave the swaps on disk, with their payees and preimages. The apps do
    /// not call `init_db` again after it, so the next wallet saves into the same store.
    #[test]
    #[serial_test::serial(pubky_swaps_store)]
    fn a_wallet_wipe_deletes_the_swaps_and_keeps_the_store_usable() {
        let base = tempfile::tempdir().unwrap();
        crate::init_db(base.path().to_str().unwrap().to_string()).unwrap();
        let swap = || {
            restore(&listed_swap(
                SEED,
                Some(keys::owner_ref(&keys::new_index())),
            ))
            .expect("restored")
        };
        let old = swap();
        store::create(&old, store::wipe_count()).unwrap();
        let dispatch = store::dir().unwrap().join("dispatch");
        std::fs::create_dir_all(&dispatch).unwrap();
        std::fs::write(dispatch.join("claim.json"), b"{}").unwrap();
        // The app's own file beside Core's.
        let apps_file = base.path().join("app.json");
        std::fs::write(&apps_file, b"{}").unwrap();
        // The wipe also drops what a sign-up looked up ahead, which other tests count on.
        let _client = crate::modules::pubky::CLIENT_CONFIG.blocking_lock();
        // One swap nobody works on, and one in the middle of an advance.
        let busy = Uuid::new_v4().to_string();
        drop(advancing_lock(&old.swap_id));
        let held = advancing_lock(&busy);

        crate::ffi_guard::runtime()
            .unwrap()
            .block_on(crate::wipe_all_databases())
            .unwrap();

        assert_eq!(std::fs::read_dir(store::dir().unwrap()).unwrap().count(), 0);
        assert!(apps_file.exists());
        assert!(!lock_or_recover(&ADVANCING, "test").contains_key(&old.swap_id));
        assert!(std::sync::Arc::ptr_eq(&held, &advancing_lock(&busy)));
        let new = swap();
        store::create(&new, store::wipe_count()).unwrap();
        assert_eq!(store::list().unwrap().len(), 1);
        assert_eq!(store::load(&new.swap_id).unwrap().key_index, new.key_index);
    }

    /// An operation that outlives a wipe used to write the old wallet's swap back.
    #[test]
    #[serial_test::serial(pubky_swaps_store)]
    fn nothing_started_before_a_wipe_is_kept_after_it() {
        let base = tempfile::tempdir().unwrap();
        store::init(base.path().to_str().unwrap()).unwrap();
        let snapshot = listed_swap(SEED, Some(keys::owner_ref(&keys::new_index())));
        let started = store::wipe_count();
        store::create(&restore(&snapshot).expect("restored"), started).unwrap();
        let record = store::load(&snapshot.accept.swap_id.to_string()).unwrap();

        wipe().unwrap();

        assert!(store::save(&record, started).is_err());
        assert!(store::create(&record, started).is_err());
        assert!(quotes_to_add_to(started).is_err());
        assert_eq!(std::fs::read_dir(store::dir().unwrap()).unwrap().count(), 0);
        assert!(quotes_to_add_to(store::wipe_count()).is_ok());
    }

    /// A commit whose swap a wipe deletes before the invoice is handed over, also when that wipe
    /// failed on another file.
    #[test]
    #[serial_test::serial(pubky_swaps_store)]
    fn a_commit_fails_once_its_swap_is_no_longer_on_file() {
        let base = tempfile::tempdir().unwrap();
        store::init(base.path().to_str().unwrap()).unwrap();
        let snapshot = listed_swap(SEED, Some(keys::owner_ref(&keys::new_index())));
        let record = restore(&snapshot).expect("restored");
        let started = store::wipe_count();
        let finish = || finish_commit("quote", &record.swap_id, started);

        store::create(&record, started).unwrap();
        finish().unwrap();
        let file = format!("{}.json", record.swap_id);
        std::fs::remove_file(store::dir().unwrap().join(file)).unwrap();
        assert!(matches!(finish(), Err(PubkySwapError::Storage { .. })));

        store::create(&record, started).unwrap();
        wipe().unwrap();
        assert!(matches!(finish(), Err(PubkySwapError::Storage { .. })));
    }

    /// A store with one swap, whose lockup is on a loopback chain and ready to be claimed.
    fn claimable_swap() -> (
        tempfile::TempDir,
        std::sync::Arc<Mutex<super::super::dispatch::tests::Chain>>,
        SwapRecord,
    ) {
        use super::super::dispatch::tests::{electrum_server, Chain};
        use bitcoin::{absolute::LockTime, transaction::Version, Amount, TxIn, TxOut};

        let base = tempfile::tempdir().unwrap();
        store::init(base.path().to_str().unwrap()).unwrap();
        let mut record = restore(&listed_swap(
            SEED,
            Some(keys::owner_ref(&keys::new_index())),
        ))
        .expect("restored");
        let keys = record_keys(&record, SEED, None).unwrap();
        let script = build_htlc_script(
            &keys.payment_hash,
            &keys.claim_pubkey,
            &record.accept.provider_pubkey_hex.parse().unwrap(),
            record.accept.timeout_block_height,
        );
        let lockup = bitcoin::Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn::default()],
            output: vec![TxOut {
                value: Amount::from_sat(record.accept.onchain_amount_sat),
                script_pubkey: ScriptBuf::new_p2wsh(&script.wscript_hash()),
            }],
        };
        let chain = std::sync::Arc::new(Mutex::new(Chain {
            tip: 1_000,
            history: vec![(990, lockup)],
            ..Default::default()
        }));
        record.electrum_url = electrum_server(chain.clone());
        store::create(&record, store::wipe_count()).unwrap();
        (base, chain, record)
    }

    /// Signs and saves the claim of a [`claimable_swap`], which the server refuses, so its preimage
    /// is still private.
    async fn save_a_private_claim(
        chain: &Mutex<super::super::dispatch::tests::Chain>,
        record: &SwapRecord,
    ) {
        chain.lock().unwrap().refuse = true;
        let started = store::wipe_count();
        advance_swap(record.swap_id.clone(), SEED.into(), None, started)
            .await
            .unwrap();
        let saved = store::load(&record.swap_id).unwrap();
        assert!(saved.claim_tx_hex.is_some() && !saved.claim_published);
        chain.lock().unwrap().refuse = false;
    }

    /// The lockup is paid for, so the contact still gets the payment: a claim signed now and one
    /// that was on file both go out when the wallet is wiped in the middle of the advance.
    #[tokio::test]
    #[serial_test::serial(pubky_swaps_store)]
    async fn a_wipe_during_an_advance_does_not_stop_its_claim() {
        for on_file in [false, true] {
            let (_base, chain, record) = claimable_swap();
            if on_file {
                save_a_private_claim(&chain, &record).await;
            }

            chain.lock().unwrap().wipe = true;
            let started = store::wipe_count();
            let status = advance_swap(record.swap_id.clone(), SEED.into(), None, started)
                .await
                .unwrap();

            assert!(matches!(
                status.state,
                PubkySwapRouteState::ClaimBroadcast { .. }
            ));
            assert_eq!(chain.lock().unwrap().sent.len(), 1);
            assert_eq!(std::fs::read_dir(store::dir().unwrap()).unwrap().count(), 0);
        }
    }

    /// An advance that waited, for the runtime or another advance of its swap, used to find no record
    /// after a wipe and never claimed the lockup.
    #[tokio::test]
    #[serial_test::serial(pubky_swaps_store)]
    async fn a_wipe_before_a_queued_advance_runs_does_not_stop_its_claim() {
        let (_base, chain, record) = claimable_swap();
        let started = store::wipe_count();
        let lock = advancing_lock(&record.swap_id);
        let other = lock_or_recover(&lock, ADVANCING_LOCK);
        let queued = tokio::spawn(advance_swap(
            record.swap_id.clone(),
            SEED.into(),
            None,
            started,
        ));
        wipe().unwrap();
        drop(other);

        let status = queued.await.unwrap().unwrap();

        assert!(matches!(
            status.state,
            PubkySwapRouteState::ClaimBroadcast { .. }
        ));
        assert_eq!(chain.lock().unwrap().sent.len(), 1);
        assert_eq!(std::fs::read_dir(store::dir().unwrap()).unwrap().count(), 0);
    }

    /// A restore after the wipe puts the swap back with the wallet's own address, and a waiting
    /// advance used to claim the contact's payment to it. Once the restored swap's claim went out,
    /// no other may follow.
    #[tokio::test]
    #[serial_test::serial(pubky_swaps_store)]
    async fn a_restore_before_a_queued_advance_runs_does_not_change_who_is_paid() {
        for restored_claimed in [false, true] {
            let (_base, chain, record) = claimable_swap();
            let mut restored = record.clone();
            restored.destination_address = super::super::dispatch::tests::address(2);
            restored.claim_fee_sat += 100;
            restored.delivered_sat -= 100;
            let started = store::wipe_count();
            let lock = advancing_lock(&record.swap_id);
            let other = lock_or_recover(&lock, ADVANCING_LOCK);
            let queued = tokio::spawn(advance_swap(
                record.swap_id.clone(),
                SEED.into(),
                None,
                started,
            ));
            wipe().unwrap();
            store::create(&restored, store::wipe_count()).unwrap();
            if restored_claimed {
                advance_blocking(restored.clone(), store::wipe_count(), SEED, None).unwrap();
            }
            let on_file = || {
                std::fs::read(
                    store::dir()
                        .unwrap()
                        .join(format!("{}.json", record.swap_id)),
                )
            };
            let before = on_file().unwrap();
            drop(other);

            queued.await.unwrap().unwrap();

            let paid = if restored_claimed { &restored } else { &record };
            let payee = parse_address(&paid.destination_address, paid.network).unwrap();
            let sent = chain.lock().unwrap().sent.clone();
            assert_eq!(sent.len(), 1 + usize::from(restored_claimed));
            for claim in sent {
                let claim: bitcoin::Transaction =
                    bitcoin::consensus::encode::deserialize_hex(&claim).unwrap();
                assert_eq!(claim.output.len(), 1);
                assert_eq!(claim.output[0].script_pubkey, payee.script_pubkey());
                assert_eq!(claim.output[0].value.to_sat(), paid.delivered_sat);
            }
            // The old wallet's call writes nothing into the restored swap.
            assert_eq!(on_file().unwrap(), before);
        }
    }

    /// A provider that reuses a swap id can have another payment restored under it. Its listed claim
    /// says nothing of the first payment, whose preimage must stay private past its window.
    #[tokio::test]
    #[serial_test::serial(pubky_swaps_store)]
    async fn another_payment_restored_under_the_id_does_not_lift_a_queued_advances_window() {
        let (_base, chain, record) = claimable_swap();
        chain.lock().unwrap().tip = record.accept.timeout_block_height - 1;
        let mut restored = record.clone();
        restored.key_index = hex::encode(keys::new_index());
        restored.destination_address = super::super::dispatch::tests::address(2);
        restored.claim_listed = true;
        let queued = advance_swap(
            record.swap_id.clone(),
            SEED.into(),
            None,
            store::wipe_count(),
        );
        wipe().unwrap();
        store::create(&restored, store::wipe_count()).unwrap();

        let status = queued.await.unwrap();

        assert!(chain.lock().unwrap().sent.is_empty());
        let restored_hash = record_payment_hash(&restored, SEED, None).unwrap();
        assert_eq!(status.payment_hash_hex, restored_hash);
    }

    /// A wipe that can't delete the files leaves the swap's record. A claim sent after it has to be
    /// on record as sent: near the timeout the next advance would give it up otherwise, with its
    /// preimage public.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(pubky_swaps_store)]
    async fn a_claim_sent_after_a_failed_wipe_is_on_record() {
        use std::os::unix::fs::PermissionsExt;

        let (_base, chain, record) = claimable_swap();
        save_a_private_claim(&chain, &record).await;
        let started = store::wipe_count();
        let advance = || advance_swap(record.swap_id.clone(), SEED.into(), None, started);
        let set_mode = |mode| {
            std::fs::set_permissions(store::dir().unwrap(), std::fs::Permissions::from_mode(mode))
                .unwrap();
        };

        set_mode(0o500);
        let wiped = wipe();
        let unsaved = advance().await;
        set_mode(0o700);
        assert!(wiped.is_err());
        // Nothing goes out while the record can't be written.
        assert!(unsaved.is_err());
        assert!(chain.lock().unwrap().sent.is_empty());

        advance().await.unwrap();
        assert_eq!(chain.lock().unwrap().sent.len(), 1);
        assert!(store::load(&record.swap_id).unwrap().claim_published);
    }

    #[test]
    #[serial_test::serial(pubky_swaps_store)]
    fn marks_a_known_swap_once_its_payment_settles() {
        let dir = std::env::temp_dir().join(format!("pubky-swaps-{}", Uuid::new_v4()));
        store::init(dir.to_str().unwrap()).unwrap();
        let mut snapshot = listed_swap(SEED, Some(keys::owner_ref(&keys::new_index())));
        snapshot.claim_observed_txid_hex = Some("ab".repeat(32));
        // Restored while the payment was in flight.
        let record = restore(&snapshot).expect("restored");
        assert!(!record.claim_listed);
        store::save(&record, store::wipe_count()).unwrap();
        let wallet = |settled| {
            HashMap::from([(
                snapshot.payment_hash_hex.clone(),
                PubkySwapSentPayment {
                    payment_hash_hex: snapshot.payment_hash_hex.clone(),
                    amount_sat: 20_500,
                    settled,
                },
            )])
        };
        let restoring = |paid| Restoring {
            electrum_url: "",
            payout_address: PAYOUT,
            claim_fee_sat: 300,
            network: bitcoin::Network::Regtest,
            mnemonic: SEED,
            passphrase: None,
            paid,
        };
        let pending = wallet(false);
        promote_listed_claim(&snapshot, &restoring(&pending), store::wipe_count()).unwrap();
        assert!(!store::load(&record.swap_id).unwrap().claim_listed);
        let settled = wallet(true);
        promote_listed_claim(&snapshot, &restoring(&settled), store::wipe_count()).unwrap();
        assert!(store::load(&record.swap_id).unwrap().claim_listed);
    }

    const TEST_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

    fn poison<T: Send>(mutex: &Mutex<T>) {
        std::thread::scope(|scope| {
            let _ = scope
                .spawn(|| {
                    let _guard = mutex.lock().unwrap();
                    panic!("poison the lock");
                })
                .join();
        });
    }

    /// A panic while the quote cache was locked used to make every later route and commit panic
    /// on `lock().unwrap()`.
    #[tokio::test]
    async fn commit_reads_the_quote_cache_after_a_panic_poisoned_it() {
        // Not asserted poisoned here: a routing test running beside this one may recover it first.
        poison(&QUOTES);
        let committed = tokio::time::timeout(
            TEST_WAIT,
            commit_route(
                "no such quote".into(),
                String::new(),
                SEED.into(),
                None,
                store::wipe_count(),
            ),
        )
        .await
        .expect("commit_route answered in time");
        assert!(
            matches!(committed, Err(PubkySwapError::NotFound { ref error_details })
                if error_details == "quote no such quote"),
            "{committed:?}"
        );
        assert!(!QUOTES.is_poisoned());
    }

    const REFUSED_ELECTRUM: &str = "tcp://127.0.0.1:1";

    /// `create` and `save` each take over the store's write lock after a panic poisoned it.
    #[test]
    #[serial_test::serial(pubky_swaps_store)]
    fn store_writers_save_after_a_panic_poisoned_the_lock() {
        let dir = std::env::temp_dir().join(format!("pubky-swaps-{}", Uuid::new_v4()));
        store::init(dir.to_str().unwrap()).unwrap();
        let mut record = restore(&listed_swap(
            SEED,
            Some(keys::owner_ref(&keys::new_index())),
        ))
        .expect("restored");

        store::poison_write_lock();
        store::create(&record, store::wipe_count()).unwrap();
        assert!(!store::load(&record.swap_id).unwrap().claim_listed);

        record.claim_listed = true;
        store::poison_write_lock();
        store::save(&record, store::wipe_count()).unwrap();
        assert!(store::load(&record.swap_id).unwrap().claim_listed);
    }

    /// A panic during an advance used to poison the swap's lock, and every later advance of that
    /// swap panicked on a blocking thread instead of claiming.
    #[tokio::test]
    #[serial_test::serial(pubky_swaps_store)]
    async fn advances_a_swap_after_a_panic_poisoned_its_locks() {
        let dir = std::env::temp_dir().join(format!("pubky-swaps-{}", Uuid::new_v4()));
        store::init(dir.to_str().unwrap()).unwrap();
        let mut snapshot = listed_swap(SEED, Some(keys::owner_ref(&keys::new_index())));
        snapshot.claim_observed_txid_hex = Some("ab".repeat(32));
        let mut record = restore(&snapshot).expect("restored");
        // Nothing listens here, so the advance below fails at the chain whatever runs locally.
        record.electrum_url = REFUSED_ELECTRUM.into();
        store::save(&record, store::wipe_count()).unwrap();

        let lock = advancing_lock(&record.swap_id);
        poison(&lock);
        poison(&ADVANCING);
        assert!(lock.is_poisoned() && ADVANCING.is_poisoned());

        // The restore path takes the same lock and still updates the record.
        let paid = HashMap::from([(
            snapshot.payment_hash_hex.clone(),
            PubkySwapSentPayment {
                payment_hash_hex: snapshot.payment_hash_hex.clone(),
                amount_sat: 20_500,
                settled: true,
            },
        )]);
        let wallet = Restoring {
            electrum_url: "",
            payout_address: PAYOUT,
            claim_fee_sat: 300,
            network: bitcoin::Network::Regtest,
            mnemonic: SEED,
            passphrase: None,
            paid: &paid,
        };
        promote_listed_claim(&snapshot, &wallet, store::wipe_count()).unwrap();
        assert!(store::load(&record.swap_id).unwrap().claim_listed);
        assert!(!lock.is_poisoned() && !ADVANCING.is_poisoned());

        // `advance_swap` gets past the lock and fails on its own terms: nothing listens at the
        // record's Electrum URL, so it stops at the chain with a typed error and saves nothing.
        poison(&lock);
        let advanced = tokio::time::timeout(
            TEST_WAIT,
            advance_swap(
                record.swap_id.clone(),
                SEED.into(),
                None,
                store::wipe_count(),
            ),
        )
        .await
        .expect("advance_swap answered in time");
        assert!(
            matches!(advanced, Err(PubkySwapError::Chain { ref error_details })
                if error_details.contains("Connection refused")),
            "{advanced:?}"
        );
        assert!(!lock.is_poisoned());

        let missing = tokio::time::timeout(
            TEST_WAIT,
            advance_swap(
                "no such swap".into(),
                SEED.into(),
                None,
                store::wipe_count(),
            ),
        )
        .await
        .expect("advance_swap answered in time");
        assert!(
            matches!(missing, Err(PubkySwapError::NotFound { .. })),
            "{missing:?}"
        );
    }

    /// One provider's probe or list task that panics is skipped: the others' answers still
    /// arrive and the caller neither panics nor waits forever.
    #[tokio::test]
    async fn next_joined_skips_a_task_that_panicked() {
        let mut tasks = tokio::task::JoinSet::new();
        for provider in ["first", "broken", "last"] {
            tasks.spawn(async move {
                if provider == "broken" {
                    panic!("probe blew up");
                }
                provider
            });
        }
        let mut answered = vec![];
        let drained = tokio::time::timeout(TEST_WAIT, async {
            while let Some(provider) = next_joined(&mut tasks, "test probe").await {
                answered.push(provider);
            }
        })
        .await;
        assert!(drained.is_ok(), "the tasks did not finish in time");
        answered.sort_unstable();
        assert_eq!(answered, ["first", "last"]);
        assert!(next_joined(&mut tasks, "test probe").await.is_none());
    }

    #[test]
    fn ignores_a_listed_claim_while_the_payment_is_pending() {
        // Past the window, claiming on a bare listing would hand the provider the preimage and
        // its refund: only a settled payment shows the preimage is public.
        let mut snapshot = listed_swap(SEED, Some(keys::owner_ref(&keys::new_index())));
        snapshot.claim_observed_txid_hex = Some("ab".repeat(32));
        assert!(!restore(&snapshot).expect("restored").claim_listed);
    }

    #[test]
    fn rebuilds_a_saved_claim_of_a_replaced_lockup() {
        let spent = OutPoint::new("11".repeat(32).parse().unwrap(), 0);
        let replaced = OutPoint::new("22".repeat(32).parse().unwrap(), 0);
        let claim = bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: spent,
                ..Default::default()
            }],
            output: vec![],
        };
        let claim = bitcoin::consensus::encode::serialize_hex(&claim);
        assert!(claim_spends(&claim, spent));
        assert!(!claim_spends(&claim, replaced));
        assert!(!claim_spends("not a transaction", spent));
    }

    #[test]
    fn only_an_answer_from_the_server_counts_as_a_refusal() {
        use electrum_client::Error;
        let refused = || Error::Protocol(serde_json::json!({"message": "min relay fee not met"}));
        let lost = || Error::IOError(std::io::Error::from(std::io::ErrorKind::TimedOut));
        assert!(is_refusal(&refused()));
        assert!(!is_refusal(&lost()));
        // A transport error after the single attempt, or retries that hid an earlier one.
        assert!(!is_refusal(&Error::AllAttemptsErrored(vec![])));
        assert!(!is_refusal(&Error::AllAttemptsErrored(vec![
            lost(),
            refused()
        ])));
    }

    const MNEMONIC: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    fn onchain_contact() -> PaykitEndpoint {
        PaykitEndpoint {
            method_id: "btc-regtest-p2wpkh".into(),
            value: "bcrt1qdp8zwu9xk08p3dvkz4qyavmfaadkr4lnvwfah2".into(),
        }
    }

    fn request(service_legs: Vec<ServiceRouteLeg>) -> PaykitRouteRequest {
        PaykitRouteRequest {
            amount: PaykitAmount::sats(20_000),
            contact_endpoints: vec![onchain_contact()],
            balances: vec![],
            providers: vec![],
            fee_rate_sat_vb: 2,
            mode: None,
            service_legs,
        }
    }

    async fn route(request: PaykitRouteRequest) -> PaykitRoute {
        route_paykit_payment(
            request,
            bitcoin::Network::Regtest,
            MNEMONIC.into(),
            None,
            store::wipe_count(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn routes_an_onchain_contact_through_a_service_without_providers() {
        let leg = ServiceRouteLeg {
            service: "spark".into(),
            endpoint: onchain_contact(),
            delivered: PaykitAmount::sats(20_000),
            debit: PaykitAmount::sats(20_300),
            atomicity: "trusted".into(),
            valid_until_unix: 0,
        };
        let PaykitRoute::Service { leg: picked } = route(request(vec![leg.clone()])).await else {
            panic!("expected a service route");
        };
        assert_eq!(picked, leg);
    }

    #[tokio::test]
    async fn routes_through_a_service_on_mainnet_where_swaps_are_refused() {
        let mainnet_contact = PaykitEndpoint {
            method_id: "btc-bitcoin-p2wpkh".into(),
            value: "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu".into(),
        };
        let leg = ServiceRouteLeg {
            service: "spark".into(),
            endpoint: mainnet_contact.clone(),
            delivered: PaykitAmount::sats(20_000),
            debit: PaykitAmount::sats(20_300),
            atomicity: "trusted".into(),
            valid_until_unix: 0,
        };
        let mut request = request(vec![leg.clone()]);
        request.contact_endpoints = vec![mainnet_contact];
        request.providers = vec!["pubky-provider".into()];
        let route = route_paykit_payment(
            request,
            bitcoin::Network::Bitcoin,
            MNEMONIC.into(),
            None,
            store::wipe_count(),
        )
        .await;
        assert!(matches!(route, Ok(PaykitRoute::Service { leg: picked }) if picked == leg));
    }

    #[tokio::test]
    async fn never_asks_swap_providers_for_a_usdt_amount() {
        let mut request = request(vec![]);
        request.amount = PaykitAmount {
            asset: "usdt".into(),
            decimals: 6,
            atomic: 5_000_000,
        };
        request.providers = vec!["pubky-provider".into()];
        let PaykitRoute::None { reason } = route(request).await else {
            panic!("expected no route");
        };
        assert_eq!(
            reason,
            "No balance can reach an endpoint this contact accepts."
        );
    }

    #[tokio::test]
    async fn explains_why_nothing_routes_without_providers_or_services() {
        let PaykitRoute::None { reason } = route(request(vec![])).await else {
            panic!("expected no route");
        };
        assert_eq!(reason, "No swap provider is set up.");
    }

    fn offer_with(features: &[&str]) -> SwapOffer {
        SwapOffer {
            request_id: None,
            offer_id: Uuid::nil(),
            provider_pkarr: "provider".into(),
            network: swap_common::NetworkSpec::Regtest,
            directions: vec![SwapDirection::Reverse],
            min_amount_sat: 10_000,
            max_amount_sat: 1_000_000,
            base_fee_sat: 100,
            fee_ppm: 2_500,
            required_confirmations: 1,
            htlc_timeout_blocks: 144,
            lightning_node_id: None,
            valid_until_unix: 0,
            fund_within_secs: 60,
            onchain_fee_sat: 500,
            fee_rate_sat_vb: 2,
            protocol_version: PROTOCOL_VERSION,
            features: features.iter().map(|f| f.to_string()).collect(),
        }
    }

    #[test]
    fn asks_for_the_claimable_hint_only_from_a_provider_that_sends_it() {
        let signed = [PAYKIT_CAP_FEATURE, DIRECT_RPC_FEATURE];
        assert!(quote_features(&offer_with(&signed)).is_empty());
        let hinting = offer_with(&[
            PAYKIT_CAP_FEATURE,
            DIRECT_RPC_FEATURE,
            CLAIMABLE_HINT_FEATURE,
        ]);
        assert_eq!(quote_features(&hinting), [CLAIMABLE_HINT_FEATURE]);
    }

    #[test]
    fn takes_a_wake_only_from_a_provider_that_sends_the_hint_and_wakes() {
        assert!(!takes_wake(&offer_with(&[])));
        assert!(!takes_wake(&offer_with(&[CLAIMABLE_HINT_FEATURE])));
        assert!(!takes_wake(&offer_with(&[SWAP_WAKE_FEATURE])));
        assert!(takes_wake(&offer_with(&[
            CLAIMABLE_HINT_FEATURE,
            SWAP_WAKE_FEATURE
        ])));
    }

    const TOKEN: &str =
        "wkg_0123456789abcdef0123456789abcdef_abcdefghijklmnopqrstuvwxyz0123456789-_ABCDEFG";
    const GATEWAY: &str = "https://wake.bitkit.to";

    #[test]
    fn builds_the_wake_capability_providers_take() {
        let swap_id = Uuid::new_v4();
        let message = wake_capability(swap_id, GATEWAY.into(), TOKEN.into(), 2_000, 1_000).unwrap();
        let wire = serde_json::to_value(&message).unwrap();
        assert_eq!(wire["type"], "SwapWakeCapability");
        assert_eq!(wire["swap_id"], swap_id.to_string());
        assert_eq!(
            wire["capability"],
            serde_json::json!({
                "v": 1,
                "gateway": GATEWAY,
                "topics": ["swap.claimable"],
                "token": TOKEN,
                "expires_at": 2_000,
            })
        );
        assert!(!format!("{message:?}").contains(TOKEN));
    }

    #[test]
    fn refuses_a_wake_capability_without_naming_its_token() {
        let long = format!("wkg_{}", "a".repeat(WAKE_TOKEN_MAX_LEN));
        let refused = [
            (GATEWAY, "wks_not_a_grant", 2_000),
            (GATEWAY, long.as_str(), 2_000),
            (GATEWAY, "wkg_has space", 2_000),
            (GATEWAY, TOKEN, 1_000),
            (" ", TOKEN, 2_000),
        ];
        for (gateway, token, expires_at) in refused {
            let error =
                wake_capability(Uuid::nil(), gateway.into(), token.into(), expires_at, 1_000)
                    .unwrap_err();
            assert!(matches!(error, PubkySwapError::InvalidInput { .. }));
            assert!(!error.to_string().contains(token), "{error}");
        }
    }

    #[test]
    fn reads_the_providers_answer_without_naming_the_token() {
        let snapshot = listed_swap(SEED, None);
        let swap_id = snapshot.accept.swap_id;
        let mut claimable = snapshot.clone();
        claimable.claimable = true;
        let answer = |reply| snapshot_claimable(reply, swap_id).map_err(|e| e.redact(TOKEN));

        assert!(!answer(SwapMessage::SwapStatusSnapshot(snapshot.clone())).unwrap());
        assert!(answer(SwapMessage::SwapStatusSnapshot(claimable)).unwrap());
        assert!(matches!(
            snapshot_claimable(SwapMessage::SwapStatusSnapshot(snapshot), Uuid::nil()),
            Err(PubkySwapError::Validation { .. })
        ));
        let refusal = Reject {
            code: Some("invalid_request".into()),
            request_id: None,
            swap_id: Some(swap_id),
            quote_id: None,
            reason: format!("grant {TOKEN} is not on the allowlist"),
        };
        let error = answer(SwapMessage::Reject(refusal)).unwrap_err();
        assert!(matches!(error, PubkySwapError::Refused { .. }));
        assert!(!error.to_string().contains(TOKEN), "{error}");
    }

    #[test]
    fn a_record_saved_before_wakes_takes_none() {
        let record = restore(&listed_swap(
            SEED,
            Some(keys::owner_ref(&keys::new_index())),
        ))
        .expect("restored");
        let mut saved = serde_json::to_value(&record).unwrap();
        saved.as_object_mut().unwrap().remove("takes_wake");
        let loaded: SwapRecord = serde_json::from_value(saved).unwrap();
        assert!(!loaded.takes_wake);
    }
}

#[cfg(test)]
mod live_tests {
    //! Against a running regtest provider:
    //! `PUBKY_SWAPS_PROVIDER=<z32>[,<contact z32>…] PUBKY_SWAPS_ELECTRUM=tcp://127.0.0.1:60001
    //! PUBKY_SWAPS_DESTINATION=<bcrt1…> cargo test --lib pubky_swaps::client::live_tests -- --ignored`
    use super::*;
    use crate::modules::paykit_route::{PaykitAmount, PaykitBalance};

    const MNEMONIC: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a running regtest Pubky Swaps provider"]
    #[serial_test::serial(pubky_swaps_store)]
    async fn routes_an_onchain_contact_through_the_provider_and_commits() {
        let provider = std::env::var("PUBKY_SWAPS_PROVIDER").unwrap();
        let electrum = std::env::var("PUBKY_SWAPS_ELECTRUM").unwrap();
        let destination = std::env::var("PUBKY_SWAPS_DESTINATION").unwrap();
        let dir = std::env::temp_dir().join(format!("pubky-swaps-{}", Uuid::new_v4()));
        store::init(dir.to_str().unwrap()).unwrap();

        let mut providers: Vec<String> = provider.split(',').map(str::to_string).collect();
        let provider = providers[0].clone();
        let edges = provider_edges(provider.clone(), MNEMONIC.into(), None)
            .await
            .unwrap();
        assert!(edges.iter().any(|e| e.direction == "reverse"), "{edges:?}");

        let request = PaykitRouteRequest {
            amount: PaykitAmount::sats(20_000),
            contact_endpoints: vec![PaykitEndpoint {
                method_id: "btc-regtest-p2wpkh".into(),
                value: destination.clone(),
            }],
            balances: vec![PaykitBalance {
                rail: "lightning".into(),
                amount: PaykitAmount::sats(500_000),
            }],
            providers: std::mem::take(&mut providers),
            fee_rate_sat_vb: 2,
            mode: None,
            service_legs: vec![],
        };
        let route = route_paykit_payment(
            request,
            bitcoin::Network::Regtest,
            MNEMONIC.into(),
            None,
            store::wipe_count(),
        )
        .await
        .unwrap();
        let PaykitRoute::Swap { quote } = route else {
            panic!("expected a swap route, got {route:?}");
        };
        assert_eq!(quote.delivered_sat, 20_000);
        assert_eq!(quote.lock_sat, 20_000 + quote.claim_fee_sat);
        assert!(quote.debit_sat > quote.lock_sat);

        let payment = commit_route(
            quote.quote_id.clone(),
            electrum,
            MNEMONIC.into(),
            None,
            store::wipe_count(),
        )
        .await
        .unwrap();
        assert_eq!(payment.destination_address, destination);
        assert!(payment.invoice.starts_with("lnbcrt"), "{}", payment.invoice);
        let status = advance_swap(
            payment.swap_id.clone(),
            MNEMONIC.into(),
            None,
            store::wipe_count(),
        )
        .await
        .unwrap();
        assert!(matches!(
            status.state,
            PubkySwapRouteState::AwaitingLockup { .. }
        ));
        log::info!("quote {quote:?}\npayment {payment:?}");

        // The rest of the journey, with `PUBKY_SWAPS_PAY_CMD` paying the hold invoice it is given
        // from a Lightning-only node, and `PUBKY_SWAPS_MINE_CMD` mining a block.
        let (Ok(pay), Ok(mine)) = (
            std::env::var("PUBKY_SWAPS_PAY_CMD"),
            std::env::var("PUBKY_SWAPS_MINE_CMD"),
        ) else {
            return;
        };
        let sh = |cmd: &str| {
            std::process::Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .spawn()
                .unwrap()
        };
        // The payment settles only once the claim reveals the preimage, so it runs alongside.
        let mut paying = sh(&format!("{pay} {}", payment.invoice));
        let txid = loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            assert!(sh(&mine).wait().unwrap().success());
            let status = advance_swap(
                payment.swap_id.clone(),
                MNEMONIC.into(),
                None,
                store::wipe_count(),
            )
            .await
            .unwrap();
            log::info!("{:?}", status.state);
            match status.state {
                PubkySwapRouteState::Claimed { txid } => break txid,
                PubkySwapRouteState::Failed { reason } => panic!("{reason}"),
                _ => {}
            }
        };
        assert!(
            paying.wait().unwrap().success(),
            "the payment did not settle"
        );
        let claim = electrum_with_retries(&std::env::var("PUBKY_SWAPS_ELECTRUM").unwrap(), 3)
            .unwrap()
            .transaction_get(&txid.parse().unwrap())
            .unwrap();
        let contact = parse_address(&destination, bitcoin::Network::Regtest)
            .unwrap()
            .script_pubkey();
        assert!(claim
            .output
            .iter()
            .any(|out| out.script_pubkey == contact && out.value.to_sat() == 20_000));
        log::info!("claimed {txid}: 20000 sat to {destination}");
    }
}
