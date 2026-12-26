//! The proofs this wallet sent to the payees, for what the ledger lacks:
//! subscription periods paid by hand, payments in USDT, and those from before
//! Bitkit 3.1. A failed payment has no proof.
use std::collections::{hash_map::Entry, HashMap};

use chrono::{DateTime, Utc};
use serde::{de::IgnoredAny, Deserialize};

use super::{
    archive::Proof,
    history::{canonical_id, timestamp, validate_amount},
    requests::Requests,
    validate_peer, LegacyPaykitPaymentAttempt,
    LegacyPaykitPaymentOutcome::{Failed, Succeeded, Unresolved},
};

/// Bitkit 3.2 showed a request in another currency by its amount in sats.
const ASSETS: [&str; 3] = ["btc", "usd", "usdt"];

#[derive(Deserialize)]
struct Event {
    event_id: String,
    payment_request_id: String,
    billing_period: Option<Period>,
    /// Only a payment by an Allowance has one.
    allowance_id: Option<IgnoredAny>,
    /// What tells the payee of the payment. A message without it proves nothing.
    #[serde(rename = "proof")]
    _proof: HashMap<String, IgnoredAny>,
}

#[derive(Deserialize)]
struct Period {
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
}

#[derive(Deserialize)]
struct RequestEvent {
    request: Terms,
}

#[derive(Deserialize)]
struct Terms {
    amount: Amount,
    recurrence: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct Amount {
    value: String,
    asset: String,
}

/// Adds the payments the ledger lacks. If it has an unresolved attempt for the
/// same request and period, that one is paid, as its proof says: the attempt
/// itself may never have gone out.
pub(super) fn add(
    proofs: Vec<Proof<'_>>,
    received: &Requests<'_>,
    attempts: &mut Vec<LegacyPaykitPaymentAttempt>,
    owner: &str,
) {
    let occasion = |attempt: &LegacyPaykitPaymentAttempt| {
        (
            attempt.counterparty.clone(),
            attempt.payment_request_id.clone(),
            attempt.period_starts_at.clone(),
            attempt.period_ends_at.clone(),
        )
    };
    let mut known: HashMap<_, _> = attempts
        .iter()
        .enumerate()
        .filter(|(_, attempt)| attempt.outcome != Failed)
        .map(|(i, attempt)| (occasion(attempt), i))
        .collect();
    for proof in proofs {
        let Some(paid) = paid(&proof, received, owner) else {
            continue;
        };
        match known.entry(occasion(&paid)) {
            Entry::Occupied(i) => {
                let attempt = &mut attempts[*i.get()];
                if attempt.outcome == Unresolved {
                    // The ID stays: a newer copy of the state can have this attempt as succeeded.
                    *attempt = LegacyPaykitPaymentAttempt {
                        attempt_id: std::mem::take(&mut attempt.attempt_id),
                        ..paid
                    };
                }
            }
            Entry::Vacant(i) => {
                i.insert(attempts.len());
                attempts.push(paid);
            }
        }
    }
}

/// `None` unless the proof and the one request it is for can be read.
fn paid(
    proof: &Proof<'_>,
    received: &Requests<'_>,
    owner: &str,
) -> Option<LegacyPaykitPaymentAttempt> {
    validate_peer(proof.peer, owner).ok()?;
    let event: Event = serde_json::from_str(proof.json).ok()?;
    let request = received.get(proof.peer, &event.payment_request_id)?;
    let RequestEvent { request } = serde_json::from_str(request).ok()?;
    let Amount { value, asset } = request.amount;
    validate_amount((&value, &asset)).ok()?;
    // Each payment of a subscription is for a period, and no other one is.
    let period = event.billing_period;
    if !canonical_id(&event.event_id)
        || !canonical_id(&event.payment_request_id)
        || !ASSETS.contains(&asset.as_str())
        || period.is_some() != request.recurrence.is_some()
        || period.as_ref().is_some_and(|p| p.starts_at >= p.ends_at)
    {
        return None;
    }
    let (period_starts_at, period_ends_at) = period
        .map(|p| (timestamp(p.starts_at), timestamp(p.ends_at)))
        .unzip();
    Some(LegacyPaykitPaymentAttempt {
        counterparty: proof.peer.to_owned(),
        payment_request_id: event.payment_request_id,
        period_starts_at,
        period_ends_at,
        attempt_id: event.event_id,
        amount: value,
        asset,
        admitted_at: timestamp(proof.created_at),
        outcome: Succeeded,
        is_automatic: event.allowance_id.is_some(),
        note: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{modules::legacy_paykit::archive::Request, LegacyPaykitPaymentOutcome};

    const OWNER: &str = "tkrq8zmwb8a3m9k15csu3q17qmfgqnp9dskbrg9uq1rydpyxp7qy";
    const PEER: &str = "a53kaica1hg81a3znuj6szbw469h84jpwsg8gifuxgmpujfx8k3y";
    const OTHER: &str = "orhzqdiexwmi6iidktucgud63ufa5nwtsuzdxe176a8izd6jsqky";
    const REQUEST: &str = "aaaabbbb-1111-4222-8333-000000000001";
    const FIRST: &str = "bbbbcccc-1111-4222-8333-000000000001";
    const SECOND: &str = "bbbbcccc-1111-4222-8333-000000000002";
    const JUNE: &str = r#"{"starts_at":"2026-06-01T00:00:00Z","ends_at":"2026-07-01T00:00:00Z"}"#;
    const JULY: &str = r#"{"starts_at":"2026-07-01T00:00:00Z","ends_at":"2026-08-01T00:00:00Z"}"#;

    fn request(value: &str, asset: &str) -> String {
        format!(
            r#"{{"payment_request_id":"{REQUEST}","request":{{"amount":{{"value":"{value}","asset":"{asset}"}},"recurrence":null}}}}"#
        )
    }

    fn subscription(value: &str, asset: &str) -> String {
        request(value, asset).replace(r#""recurrence":null"#, r#""recurrence":{"every":1}"#)
    }

    fn proof(id: &str, period: &str) -> String {
        format!(
            r#"{{"event_id":"{id}","payment_request_id":"{REQUEST}","billing_period":{period},"proof":{{}}}}"#
        )
    }

    fn attempt(
        period: Option<(&str, &str)>,
        outcome: LegacyPaykitPaymentOutcome,
    ) -> LegacyPaykitPaymentAttempt {
        LegacyPaykitPaymentAttempt {
            counterparty: PEER.into(),
            payment_request_id: REQUEST.into(),
            period_starts_at: period.map(|p| p.0.into()),
            period_ends_at: period.map(|p| p.1.into()),
            attempt_id: "attempt".into(),
            amount: "0.0003".into(),
            asset: "btc".into(),
            admitted_at: "2026-06-22T12:00:00Z".into(),
            outcome,
            is_automatic: true,
            note: None,
        }
    }

    /// The payments when `PEER` sent these requests and got these proofs.
    fn paid(
        requests: &[&str],
        proofs: &[&str],
        attempts: Vec<LegacyPaykitPaymentAttempt>,
    ) -> Vec<LegacyPaykitPaymentAttempt> {
        paid_to(PEER, requests, proofs, attempts)
    }

    fn paid_to(
        peer: &str,
        requests: &[&str],
        proofs: &[&str],
        mut attempts: Vec<LegacyPaykitPaymentAttempt>,
    ) -> Vec<LegacyPaykitPaymentAttempt> {
        let requests = requests.iter().map(|json| Request { peer: PEER, json });
        let created_at = "2026-06-23T08:00:00Z".parse().unwrap();
        let proofs = proofs.iter().map(|json| Proof {
            peer,
            json,
            created_at,
        });
        add(
            proofs.collect(),
            &Requests::new(requests.collect()),
            &mut attempts,
            OWNER,
        );
        attempts
    }

    fn ids(attempts: &[LegacyPaykitPaymentAttempt]) -> Vec<&str> {
        attempts.iter().map(|a| a.attempt_id.as_str()).collect()
    }

    #[test]
    fn test_legacy_paykit_proof_and_attempt_are_one_payment() {
        let (once, monthly) = (request("0.0002", "btc"), subscription("0.0002", "btc"));
        let june = ("2026-06-01T00:00:00Z", "2026-07-01T00:00:00Z");
        for (request, json, period) in [(once, "null", None), (monthly, JUNE, Some(june))] {
            let proof = proof(FIRST, json);
            let with = |attempts| paid(&[&request], &[&proof], attempts);
            let mut by_hand = with(vec![]);
            assert_eq!(ids(&by_hand), [FIRST]);
            assert!(by_hand[0].outcome == Succeeded && !by_hand[0].is_automatic);
            assert_eq!(by_hand[0].admitted_at, "2026-06-23T08:00:00Z");
            // The payment that went through came after the one that failed.
            let again = with(vec![attempt(period, Failed)]);
            assert_eq!(ids(&again), ["attempt", FIRST]);
            assert!(again[0].outcome == Failed && again[1..] == by_hand[..]);
            let done = with(vec![attempt(period, Succeeded)]);
            assert!(done == [attempt(period, Succeeded)]);
            // An Allowance's attempt that never went out, and then the payment by hand.
            by_hand[0].attempt_id = "attempt".into();
            assert!(with(vec![attempt(period, Unresolved)]) == by_hand);
        }
    }

    #[test]
    fn test_legacy_paykit_each_period_is_one_payment() {
        let request = subscription("0.0002", "btc");
        let (june, again, july) = (proof(FIRST, JUNE), proof(SECOND, JUNE), proof(SECOND, JULY));
        assert_eq!(
            ids(&paid(&[&request], &[&june, &july], vec![])),
            [FIRST, SECOND]
        );
        assert_eq!(ids(&paid(&[&request], &[&june, &again], vec![])), [FIRST]);
        let open = |starts_at, ends_at| attempt(Some((starts_at, ends_at)), Unresolved);
        let of_june = || open("2026-06-01T00:00:00Z", "2026-07-01T00:00:00Z");
        let of_july = || open("2026-07-01T00:00:00Z", "2026-08-01T00:00:00Z");
        let of_a_week = || open("2026-07-01T00:00:00Z", "2026-07-08T00:00:00Z");
        // Both ends count, in whichever order the attempts come.
        for (attempts, expected) in [
            (vec![of_june()], [Unresolved, Succeeded]),
            (vec![of_a_week()], [Unresolved, Succeeded]),
            (vec![of_a_week(), of_july()], [Unresolved, Succeeded]),
            (vec![of_july(), of_a_week()], [Succeeded, Unresolved]),
        ] {
            let paid = paid(&[&request], &[&july], attempts);
            assert!(paid.iter().map(|a| &a.outcome).eq(&expected));
            let paid = paid.iter().find(|a| a.outcome == Succeeded).unwrap();
            assert_eq!(paid.period_ends_at.as_deref(), Some("2026-08-01T00:00:00Z"));
        }
    }

    #[test]
    fn test_legacy_paykit_proof_takes_the_amount_and_allowance() {
        for (value, asset) in [("0.0002", "btc"), ("5.00", "usd"), ("5", "usdt")] {
            let paid = paid(&[&request(value, asset)], &[&proof(FIRST, "null")], vec![]);
            assert_eq!(
                (paid[0].amount.as_str(), paid[0].asset.as_str()),
                (value, asset)
            );
        }
        let by_allowance = proof(FIRST, "null").replace(
            r#""proof""#,
            r#""allowance_id":"eeeeaaaa-1111-4222-8333-000000000001","proof""#,
        );
        assert!(paid(&[&request("1", "btc")], &[&by_allowance], vec![])[0].is_automatic);
    }

    #[test]
    fn test_legacy_paykit_unclear_proof_is_no_payment() {
        let monthly = subscription("0.0002", "btc");
        let clear = proof(SECOND, JULY);
        let reversed = JUNE.replace("2026-07", "2026-05");
        for unclear in [
            "not JSON".to_owned(),
            "{}".to_owned(),
            proof("no ID", JUNE),
            proof(FIRST, "null"),
            proof(FIRST, r#""June""#),
            proof(FIRST, &reversed),
            proof(FIRST, JUNE).replace(REQUEST, "aaaabbbb-1111-4222-8333-000000000002"),
            proof(FIRST, JUNE).replace(r#","proof":{}"#, ""),
            proof(FIRST, JUNE).replace("{}", "null"),
        ] {
            let paid = paid(&[&monthly], &[&unclear, &clear], vec![]);
            assert_eq!(ids(&paid), [SECOND], "{unclear}");
        }
        for requests in [
            &[][..],
            &["not JSON"],
            &[&request("0.0002", "btc")],
            &[&subscription("a lot", "btc")],
            &[&subscription("5.00", "eur")],
            &[&monthly, &subscription("0.0003", "btc")],
        ] {
            assert!(paid(requests, &[&clear], vec![]).is_empty(), "{requests:?}");
        }
        assert!(paid_to(OTHER, &[&monthly], &[&clear], vec![]).is_empty());
        // An attempt stays as it was when the request for the proof is missing.
        let period = Some(("2026-07-01T00:00:00Z", "2026-08-01T00:00:00Z"));
        let left = paid(&[], &[&clear], vec![attempt(period, Unresolved)]);
        assert!(left == [attempt(period, Unresolved)]);
    }
}
