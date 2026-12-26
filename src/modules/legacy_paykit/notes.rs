//! What a payee wrote about the requests behind the attempts and receipts.
use std::collections::HashMap;

use serde::Deserialize;

use super::{archive::Request, LegacyPaykitPaymentAttempt, LegacyPaykitReceipt};

/// Bitkit 3.2 showed no more of a note.
const MAX_CHARS: usize = 256;

#[derive(Deserialize)]
struct Id {
    payment_request_id: String,
}

#[derive(Deserialize)]
struct Event {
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

/// The counterparty and the request of an attempt or receipt, and its note.
type Row<'a> = (&'a str, &'a str, &'a mut Option<String>);

/// An attempt and a payee's receipt take the note of a request that was
/// received, a receipt made here that of one that was sent.
pub(super) fn add(
    sent: Vec<Request<'_>>,
    received: Vec<Request<'_>>,
    attempts: &mut [LegacyPaykitPaymentAttempt],
    receipts: &mut [LegacyPaykitReceipt],
) {
    let mut paid: Vec<Row> = attempts
        .iter_mut()
        .map(|a| {
            (
                a.counterparty.as_str(),
                a.payment_request_id.as_str(),
                &mut a.note,
            )
        })
        .collect();
    let mut issued = Vec::new();
    for receipt in receipts {
        let Some(id) = receipt.payment_request_id.as_deref() else {
            continue;
        };
        let row = (receipt.counterparty.as_str(), id, &mut receipt.note);
        if receipt.prepared_locally {
            issued.push(row);
        } else {
            paid.push(row);
        }
    }
    fill(received, paid);
    fill(sent, issued);
}

/// A request that can't be read, or that came in two versions, has no note.
fn fill(requests: Vec<Request<'_>>, rows: Vec<Row<'_>>) {
    let index: HashMap<_, _> = rows
        .iter()
        .enumerate()
        .map(|(i, (peer, id, _))| ((*peer, *id), i))
        .collect();
    let mut found = vec![None; rows.len()];
    for Request { peer, json } in requests {
        let Ok(Id { payment_request_id }) = serde_json::from_str(json) else {
            continue;
        };
        let Some(&i) = index.get(&(peer, payment_request_id.as_str())) else {
            continue;
        };
        match &mut found[i] {
            None => found[i] = Some((json, note(json))),
            // A peer sends a request again as it was until it is confirmed.
            Some((first, note)) if *first != json => *note = None,
            Some(_) => {}
        }
    }
    for (peer, id, note) in rows {
        *note = found[index[&(peer, id)]]
            .as_ref()
            .and_then(|(_, note)| note.clone());
    }
}

/// The note on one line, `None` when there is none or it says nothing.
fn note(json: &str) -> Option<String> {
    let event: Event = serde_json::from_str(json).ok()?;
    let is_break = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
    let line = event.request.metadata.note?.replace(is_break, " ");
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

    fn attempt() -> LegacyPaykitPaymentAttempt {
        LegacyPaykitPaymentAttempt {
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
        }
    }

    fn receipt(prepared_locally: bool) -> LegacyPaykitReceipt {
        LegacyPaykitReceipt {
            counterparty: PEER.into(),
            app_id: "bitkit".into(),
            receipt_id: "receipt".into(),
            payment_reference: "reference".into(),
            payment_request_id: Some(REQUEST.into()),
            period_starts_at: None,
            period_ends_at: None,
            payment_endpoint_identifier: None,
            amount: None,
            asset: None,
            prepared_locally,
            recorded_at: "2026-06-22T12:00:00Z".into(),
            note: None,
        }
    }

    fn requests<'a>(peer: &'a str, messages: &[&'a str]) -> Vec<Request<'a>> {
        messages.iter().map(|json| Request { peer, json }).collect()
    }

    /// The note of a payment for `REQUEST` when `PEER` sent these messages.
    fn note(messages: &[&str]) -> Option<String> {
        note_from(PEER, messages)
    }

    fn note_from(peer: &str, messages: &[&str]) -> Option<String> {
        let mut attempts = [attempt()];
        add(vec![], requests(peer, messages), &mut attempts, &mut []);
        attempts[0].note.take()
    }

    #[test]
    fn test_legacy_paykit_note_is_one_short_line() {
        let long = "é".repeat(MAX_CHARS + 1);
        let long_note = format!(r#"{{"note":"{long}"}}"#);
        for (metadata, expected) in [
            (r#"{"note":"Lunch"}"#, Some("Lunch")),
            (r#"{"note":" Lunch\nand tea\t"}"#, Some("Lunch and tea")),
            (
                r#"{"note":"Lunch\u2028and\u2029tea"}"#,
                Some("Lunch and tea"),
            ),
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
    fn test_legacy_paykit_note_needs_a_request_of_the_same_peer() {
        let lunch = request(REQUEST, r#"{"note":"Lunch"}"#);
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
    }

    #[test]
    fn test_legacy_paykit_request_in_two_versions_has_no_note() {
        let lunch = request(REQUEST, r#"{"note":"Lunch"}"#);
        let bare = format!(r#"{{"payment_request_id":"{REQUEST}","request":{{}}}}"#);
        for other in [
            request(REQUEST, r#"{"note":"Dinner"}"#),
            request(REQUEST, r#"{"note":7}"#),
            request(REQUEST, "{}"),
            bare,
        ] {
            assert_eq!(note(&[&lunch, &other]), None, "{other}");
            assert_eq!(note(&[&other, &lunch]), None, "{other}");
            assert_eq!(note(&[&other, &lunch, &lunch]), None, "{other}");
        }
    }

    #[test]
    fn test_legacy_paykit_note_comes_from_the_side_that_asked() {
        let lunch = request(REQUEST, r#"{"note":"Lunch"}"#);
        let rent = request(REQUEST, r#"{"note":"Rent"}"#);
        let (sent, received) = ([rent.as_str()], [lunch.as_str()]);
        for (sent, received, issued_note, paid_note) in [
            (&sent[..], &[][..], Some("Rent"), None),
            (&[], &received, None, Some("Lunch")),
            (&sent, &received, Some("Rent"), Some("Lunch")),
        ] {
            let mut attempts = [attempt()];
            let mut receipts = [receipt(false), receipt(true)];
            add(
                requests(PEER, sent),
                requests(PEER, received),
                &mut attempts,
                &mut receipts,
            );
            assert_eq!(attempts[0].note.as_deref(), paid_note);
            assert_eq!(receipts[0].note.as_deref(), paid_note);
            assert_eq!(receipts[1].note.as_deref(), issued_note);
        }
    }
}
