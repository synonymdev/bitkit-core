//! What a payee wrote about the requests behind the attempts and receipts.
use std::collections::{hash_map::Entry, HashMap, HashSet};

use serde::Deserialize;

use super::{archive::Request, LegacyPaykitPaymentAttempt, LegacyPaykitReceipt};

/// Bitkit 3.2 showed no more of a note.
const MAX_CHARS: usize = 256;

#[derive(Deserialize)]
struct Event {
    payment_request_id: String,
    request: Terms,
}

#[derive(Deserialize)]
struct Terms {
    metadata: Metadata,
}

#[derive(Deserialize)]
struct Metadata {
    note: Option<String>,
}

/// A request that can't be read, or that came in two versions, has no note.
pub(super) fn add<'a>(
    requests: impl Iterator<Item = Request<'a>>,
    attempts: &mut [LegacyPaykitPaymentAttempt],
    receipts: &mut [LegacyPaykitReceipt],
) {
    let wanted: HashSet<(&str, &str)> = attempts
        .iter()
        .map(|a| (a.counterparty.as_str(), a.payment_request_id.as_str()))
        .chain(receipts.iter().filter_map(|r| {
            let id = r.payment_request_id.as_deref()?;
            Some((r.counterparty.as_str(), id))
        }))
        .collect();
    let mut found = HashMap::new();
    for Request { peer, json } in requests {
        let Ok(event) = serde_json::from_str::<Event>(json) else {
            continue;
        };
        if !wanted.contains(&(peer, event.payment_request_id.as_str())) {
            continue;
        }
        match found.entry((peer, event.payment_request_id)) {
            Entry::Vacant(entry) => {
                entry.insert((json, event.request.metadata.note.and_then(shown)));
            }
            // A peer sends a request again as it was until it is confirmed.
            Entry::Occupied(mut entry) if entry.get().0 != json => entry.get_mut().1 = None,
            Entry::Occupied(_) => {}
        }
    }
    let note = |peer: &str, id: &str| found.get(&(peer, id.to_owned()))?.1.clone();
    for attempt in attempts {
        attempt.note = note(&attempt.counterparty, &attempt.payment_request_id);
    }
    for receipt in receipts {
        let id = receipt.payment_request_id.as_deref();
        receipt.note = id.and_then(|id| note(&receipt.counterparty, id));
    }
}

/// The note on one line, `None` when it says nothing.
fn shown(note: String) -> Option<String> {
    let line = note.replace(char::is_control, " ");
    let line: String = line.trim().chars().take(MAX_CHARS).collect();
    (!line.is_empty()).then_some(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LegacyPaykitPaymentOutcome;

    const PEER: &str = "a53kaica1hg81a3znuj6szbw469h84jpwsg8gifuxgmpujfx8k3y";
    const REQUEST: &str = "aaaabbbb-1111-4222-8333-000000000001";

    fn request(id: &str, metadata: &str) -> String {
        format!(r#"{{"payment_request_id":"{id}","request":{{"metadata":{metadata}}}}}"#)
    }

    /// The note of a payment for `REQUEST` when `PEER` sent these messages.
    fn note(messages: &[&str]) -> Option<String> {
        note_from(PEER, messages)
    }

    fn note_from(peer: &str, messages: &[&str]) -> Option<String> {
        let mut attempts = [LegacyPaykitPaymentAttempt {
            counterparty: PEER.into(),
            payment_request_id: REQUEST.into(),
            period_starts_at: None,
            period_ends_at: None,
            attempt_id: "attempt".into(),
            amount: "1".into(),
            asset: "btc".into(),
            admitted_at: "2026-06-22T12:00:00Z".into(),
            outcome: LegacyPaykitPaymentOutcome::Succeeded,
            is_automatic: false,
            note: None,
        }];
        let requests = messages.iter().map(|json| Request { peer, json });
        add(requests, &mut attempts, &mut []);
        attempts[0].note.take()
    }

    #[test]
    fn test_legacy_paykit_note_is_one_short_line() {
        let long = "é".repeat(MAX_CHARS + 1);
        let long_note = format!(r#"{{"note":"{long}"}}"#);
        for (metadata, expected) in [
            (r#"{"note":"Lunch"}"#, Some("Lunch")),
            (r#"{"note":" Lunch\nand tea\t"}"#, Some("Lunch and tea")),
            (long_note.as_str(), Some(&long["é".len()..])),
            (r#"{"note":" \n"}"#, None),
            (r#"{"note":7}"#, None),
            (r#"{"note":null}"#, None),
            ("{}", None),
        ] {
            assert_eq!(
                note(&[&request(REQUEST, metadata)]).as_deref(),
                expected,
                "{metadata}"
            );
        }
    }

    #[test]
    fn test_legacy_paykit_note_needs_one_readable_request_of_the_same_peer() {
        let lunch = request(REQUEST, r#"{"note":"Lunch"}"#);
        let dinner = request(REQUEST, r#"{"note":"Dinner"}"#);
        let other = request(
            "aaaabbbb-1111-4222-8333-000000000002",
            r#"{"note":"Other"}"#,
        );
        assert_eq!(note(&[]), None);
        assert_eq!(note(&["not JSON", "{}", &other]), None);
        assert_eq!(note_from("someone else", &[&lunch]), None);
        assert_eq!(
            note(&["not JSON", &lunch, &other, &lunch]).as_deref(),
            Some("Lunch")
        );
        assert_eq!(note(&[&lunch, &dinner]), None);
        assert_eq!(note(&[&lunch, &dinner, &lunch]), None);
    }
}
