use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::DateTime;
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::{
    archive::{
        Access, Dedup, Incoming, Issued, ParseStatus, Payment, ReceiptHistory, Received, Retrieval,
    },
    history::{normalized_id, timestamp, validate_amount},
    validate_peer, IdentityMismatch, InvalidBackup, LegacyPaykitBackupError, LegacyPaykitReceipt,
};

const KIND: &str = "paykit.receipt_access";

pub(super) fn read(
    history: ReceiptHistory<'_>,
    owner: &str,
) -> Result<Vec<LegacyPaykitReceipt>, LegacyPaykitBackupError> {
    let mut receipts = Vec::new();
    if !history.received.is_empty() {
        read_received(&history, owner, &mut receipts)?;
    }
    let mut issued_ids = HashSet::new();
    for record in history.issued {
        validate_peer(record.peer, owner)?;
        let event = event(record.access_json)?;
        if !issued_ids.insert(record.receipt_id)
            || event.event_id != record.event_id
            || event.receipt_id != record.receipt_id
            || event.location != record.location
            || event.app_id != record.app
            || !event.matches(&record.payment)
        {
            return Err(InvalidBackup);
        }
        receipts.push(event.summary(Source::Prepared(&record))?);
    }
    Ok(receipts)
}

fn read_received(
    history: &ReceiptHistory<'_>,
    owner: &str,
    receipts: &mut Vec<LegacyPaykitReceipt>,
) -> Result<(), LegacyPaykitBackupError> {
    let stream = index(&history.stream, |item| item.id)?;
    let events = index(&history.dedup, |row| (row.peer, row.event_id))?;
    let access = index(&history.access, |row| (row.peer, row.event_id))?;
    let mut seen = HashSet::new();
    for record in &history.received {
        if record.recipient != owner {
            return Err(IdentityMismatch);
        }
        validate_peer(record.issuer, owner)?;
        let key = (record.issuer, record.event_id);
        let grant = access.get(&key).ok_or(InvalidBackup)?;
        let dedup = events.get(&key).ok_or(InvalidBackup)?;
        let item = stream.get(&grant.stream_id).ok_or(InvalidBackup)?;
        if !seen.insert((record.issuer, record.receipt_id))
            || !matches_receipt(grant, record)
            || !matches_stream(grant, dedup, item)
        {
            return Err(InvalidBackup);
        }
        let event = event(item.json)?;
        if !event.matches_access(grant) {
            return Err(InvalidBackup);
        }
        receipts.push(event.summary(Source::Retrieved(record))?);
    }
    Ok(())
}

fn matches_receipt(access: &Access<'_>, record: &Received<'_>) -> bool {
    access.authorized
        && matches!(access.status, Retrieval::Retrieved)
        && access.receipt_id == record.receipt_id
        && access.app == record.app
        && access.payment == record.payment
        && access.location == record.location
        && digest(access.key) == record.key_hash
}

fn matches_stream(access: &Access<'_>, dedup: &Dedup<'_>, item: &Incoming<'_>) -> bool {
    dedup.kind == KIND
        && dedup.first == item.id
        && dedup.payload_hash == digest(item.json)
        && item.peer == access.peer
        && item.batch == access.batch_id
        && item.version == Some(1)
        && item.kind == Some(KIND)
        && item.known_kind == Some(KIND)
        && item.app == Some(access.app)
        && matches!(item.status, ParseStatus::Valid)
}

fn index<'a, T, K: Eq + Hash>(
    rows: &'a [T],
    key: impl Fn(&'a T) -> K,
) -> Result<HashMap<K, &'a T>, LegacyPaykitBackupError> {
    let mut result = HashMap::new();
    for row in rows {
        if result.insert(key(row), row).is_some() {
            return Err(InvalidBackup);
        }
    }
    Ok(result)
}

fn digest(value: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(value.as_bytes()))
}

// The stream keeps the original JSON bytes. Its digest covers those exact
// bytes, while the SDK's receipt records contain decoded strings and UUIDs.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Event {
    version: u8,
    kind: String,
    app_id: String,
    event_id: String,
    receipt_id: String,
    payment_reference: String,
    #[serde(default, deserialize_with = "present")]
    payment_request_id: Option<String>,
    #[serde(default, deserialize_with = "present")]
    billing_period: Option<Period>,
    location: String,
    #[serde(deserialize_with = "receipt_key")]
    key: Zeroizing<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Period {
    starts_at: String,
    ends_at: String,
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(de: D) -> Result<Option<T>, D::Error> {
    T::deserialize(de).map(Some)
}

fn receipt_key<'de, D: Deserializer<'de>>(de: D) -> Result<Zeroizing<String>, D::Error> {
    String::deserialize(de).map(Zeroizing::new)
}

fn event(json: &str) -> Result<Event, LegacyPaykitBackupError> {
    let mut event: Event = serde_json::from_str(json).map_err(|_| InvalidBackup)?;
    event.event_id = normalized_id(&event.event_id)?;
    event.receipt_id = normalized_id(&event.receipt_id)?;
    event.payment_request_id = event
        .payment_request_id
        .as_deref()
        .map(normalized_id)
        .transpose()?;
    let mut key = Zeroizing::new([0_u8; 32]);
    if event.version != 1
        || event.kind != KIND
        || !valid_app_id(&event.app_id)
        || !(1..=256).contains(&event.payment_reference.chars().count())
        || event.payment_reference.chars().any(char::is_control)
        || event.location != format!("/pub/paykit/v0/private/receipts/{}", event.receipt_id)
        || URL_SAFE_NO_PAD.decode_slice(event.key.as_bytes(), key.as_mut_slice()) != Ok(32)
    {
        return Err(InvalidBackup);
    }
    if let Some(period) = &event.billing_period {
        let utc = |s: &str| {
            if !s.ends_with('Z') {
                return Err(InvalidBackup);
            }
            DateTime::parse_from_rfc3339(s).map_err(|_| InvalidBackup)
        };
        if event.payment_request_id.is_none() || utc(&period.starts_at)? >= utc(&period.ends_at)? {
            return Err(InvalidBackup);
        }
    }
    Ok(event)
}

pub(super) fn valid_app_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

// Bitkit 3.2 rejects identifiers consisting only of dots, regardless of length.
pub(super) fn valid_endpoint(endpoint: &str) -> bool {
    (1..=64).contains(&endpoint.len())
        && endpoint != "private"
        && !endpoint.bytes().all(|b| b == b'.')
        && endpoint
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

enum Source<'a> {
    Retrieved(&'a Received<'a>),
    Prepared(&'a Issued<'a>),
}

impl Event {
    fn matches_access(&self, access: &Access<'_>) -> bool {
        self.event_id == access.event_id
            && self.receipt_id == access.receipt_id
            && self.location == access.location
            && self.app_id == access.app
            && self.key.as_str() == access.key
            && self.matches(&access.payment)
    }

    fn matches(&self, payment: &Payment<'_>) -> bool {
        self.payment_reference == payment.reference
            && self.payment_request_id.as_deref() == payment.request
            && self
                .billing_period
                .as_ref()
                .map(|p| (p.starts_at.as_str(), p.ends_at.as_str()))
                == payment.period
    }

    fn summary(self, source: Source<'_>) -> Result<LegacyPaykitReceipt, LegacyPaykitBackupError> {
        let (peer, endpoint, amount, at) = match source {
            Source::Retrieved(r) => (r.issuer, r.endpoint, r.amount, r.retrieved_at),
            Source::Prepared(r) => (r.peer, r.endpoint, r.amount, r.created_at),
        };
        if endpoint.is_some_and(|id| !valid_endpoint(id)) {
            return Err(InvalidBackup);
        }
        if let Some(amount) = amount {
            validate_amount(amount)?;
        }
        let (period_starts_at, period_ends_at) = self
            .billing_period
            .map(|p| (p.starts_at, p.ends_at))
            .unzip();
        Ok(LegacyPaykitReceipt {
            counterparty: peer.to_owned(),
            app_id: self.app_id,
            receipt_id: self.receipt_id,
            payment_reference: self.payment_reference,
            payment_request_id: self.payment_request_id,
            period_starts_at,
            period_ends_at,
            payment_endpoint_identifier: endpoint.map(str::to_owned),
            amount: amount.map(|a| a.0.to_owned()),
            asset: amount.map(|a| a.1.to_owned()),
            prepared_locally: matches!(source, Source::Prepared(_)),
            recorded_at: timestamp(at),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_legacy_paykit_receipt_access_validates_decoded_fields() {
        let receipt = "ddddaabb-1111-4222-8333-000000000001";
        let period =
            json!({"starts_at": "2026-06-22T12:00:00Z", "ends_at": "2026-06-23T12:00:00Z"});
        let mut valid = json!({
            "version": 1,
            "kind": KIND,
            "app_id": "bitkit",
            "event_id": "ddddeeff-1111-4222-8333-000000000001",
            "receipt_id": receipt,
            "location": format!("/pub/paykit/v0/private/receipts/{receipt}"),
            "key": "A".repeat(43),
            "payment_reference": "ref",
        });
        let accepted = |json: &serde_json::Value| event(&json.to_string()).is_ok();
        assert!(accepted(&valid));
        valid["billing_period"] = period;
        assert!(!accepted(&valid));
        valid["payment_request_id"] = json!("aaaabbbb-1111-4222-8333-000000000001");
        assert!(accepted(&valid));
        for (field, value) in [
            ("unknown", json!(true)),
            ("version", json!(2)),
            ("kind", json!("paykit.receipt")),
            ("app_id", json!("Bitkit")),
            ("app_id", json!("")),
            ("app_id", json!("a".repeat(65))),
            ("event_id", json!("ddddeeff-1111-3222-8333-000000000001")),
            ("receipt_id", json!("ddddaabb-1111-4222-4333-000000000001")),
            ("payment_request_id", json!("bad")),
            ("payment_request_id", json!(null)),
            ("payment_reference", json!("")),
            ("payment_reference", json!("bad\nreference")),
            ("payment_reference", json!("a".repeat(257))),
            ("key", json!("A".repeat(42))),
            ("key", json!("!".repeat(43))),
            ("location", json!("/pub/paykit/v0/private/receipts/another")),
            ("billing_period", json!(null)),
        ] {
            let mut invalid = valid.clone();
            invalid[field] = value;
            assert!(!accepted(&invalid), "accepted invalid {field}");
        }
        for start in ["2026-06-23T12:00:00Z", "2026-06-22T12:00:00+00:00", "badZ"] {
            valid["billing_period"]["starts_at"] = json!(start);
            assert!(!accepted(&valid));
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
