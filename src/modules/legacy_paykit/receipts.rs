//! Saved receipts are display history. Delivery events, grants and keys are
//! discarded when decoding the archive and cannot authorize a payment.
use std::collections::HashSet;

use chrono::DateTime;

use super::{
    archive::{Issued, Payment, ReceiptHistory, Received},
    history::{canonical_id, timestamp, validate_amount},
    validate_peer, LegacyPaykitReceipt,
};

enum Source<'a> {
    Retrieved(&'a Received<'a>),
    Prepared(&'a Issued<'a>),
}

pub(super) fn read(history: ReceiptHistory<'_>, owner: &str) -> Vec<LegacyPaykitReceipt> {
    let received = history.received.iter().map(Source::Retrieved);
    let issued = history.issued.iter().map(Source::Prepared);
    let mut seen = HashSet::new();
    let mut receipts = Vec::new();
    for source in received.chain(issued) {
        let (peer, app, id, payment, endpoint, amount, at) = match source {
            Source::Retrieved(r) => (
                r.issuer,
                r.app,
                r.receipt_id,
                &r.payment,
                r.endpoint,
                r.amount,
                r.retrieved_at,
            ),
            Source::Prepared(r) => (
                r.peer,
                r.app,
                r.receipt_id,
                &r.payment,
                r.endpoint,
                r.amount,
                r.created_at,
            ),
        };
        // An invalid summary must not prevent importing contacts or blocks.
        let Ok(recorded_at) = at.parse() else {
            continue;
        };
        let prepared_locally = matches!(source, Source::Prepared(_));
        if validate_peer(peer, owner).is_err()
            || !valid_app_id(app)
            || !canonical_id(id)
            || !valid_payment(payment)
            || endpoint.is_some_and(|id| !valid_endpoint(id))
            || amount.is_some_and(|value| validate_amount(value).is_err())
            || !seen.insert((prepared_locally, peer, id))
        {
            continue;
        }
        let (period_starts_at, period_ends_at) = payment
            .period
            .map(|(start, end)| (start.to_owned(), end.to_owned()))
            .unzip();
        receipts.push(LegacyPaykitReceipt {
            counterparty: peer.to_owned(),
            app_id: app.to_owned(),
            receipt_id: id.to_owned(),
            payment_reference: payment.reference.to_owned(),
            payment_request_id: payment.request.map(str::to_owned),
            period_starts_at,
            period_ends_at,
            payment_endpoint_identifier: endpoint.map(str::to_owned),
            amount: amount.map(|a| a.0.to_owned()),
            asset: amount.map(|a| a.1.to_owned()),
            prepared_locally,
            recorded_at: timestamp(recorded_at),
            note: None,
        });
    }
    receipts
}

fn valid_payment(payment: &Payment<'_>) -> bool {
    if !(1..=256).contains(&payment.reference.chars().count())
        || payment.reference.chars().any(char::is_control)
        || payment.request.is_some_and(|id| !canonical_id(id))
    {
        return false;
    }
    let Some((start, end)) = payment.period else {
        return true;
    };
    payment.request.is_some()
        && start.ends_with('Z')
        && end.ends_with('Z')
        && matches!(
            (DateTime::parse_from_rfc3339(start), DateTime::parse_from_rfc3339(end)),
            (Ok(start), Ok(end)) if start < end
        )
}

fn valid_app_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

// Bitkit 3.2 rejects identifiers consisting only of dots, regardless of length.
fn valid_endpoint(endpoint: &str) -> bool {
    (1..=64).contains(&endpoint.len())
        && endpoint != "private"
        && !endpoint.bytes().all(|b| b == b'.')
        && endpoint
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_receipt_period_requires_a_request_and_ordered_utc_dates() {
        let start = "2026-06-22T12:00:00Z";
        let end = "2026-06-23T12:00:00Z";
        let mut payment = Payment {
            reference: "reference",
            request: None,
            period: Some((start, end)),
        };
        assert!(!valid_payment(&payment));
        payment.request = Some("aaaabbbb-1111-4222-8333-000000000001");
        assert!(valid_payment(&payment));
        for invalid in [end, "2026-06-22T12:00:00+00:00", "badZ"] {
            payment.period = Some((invalid, end));
            assert!(!valid_payment(&payment));
        }
    }

    #[test]
    fn test_legacy_paykit_receipt_endpoint_names() {
        for id in ["a", "A.b_c-9", &"a".repeat(64)] {
            assert!(valid_endpoint(id));
        }
        for id in [
            "",
            ".",
            "..",
            "...",
            "private",
            "a/b",
            "a?",
            "é",
            &"a".repeat(65),
        ] {
            assert!(!valid_endpoint(id));
        }
    }
}
