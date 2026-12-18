use serde::Deserialize;

use super::{Amount, Period};

// The writer stores timestamps as strings. Parse only the displayed time
// when projecting a receipt so a bad date affects just that row.
#[derive(Deserialize)]
pub struct ReceiptHistory<'a> {
    #[serde(borrow)]
    pub received: Vec<Received<'a>>,
    pub issued: Vec<Issued<'a>>,
}

#[derive(Deserialize)]
pub(super) struct Access<'a> {
    _peer: &'a str,
    _app: &'a str,
    _authorized: bool,
    _stream_id: u64,
    _batch_id: u64,
    _event_id: &'a str,
    _receipt_id: &'a str,
    _payment: Payment<'a>,
    _location: &'a str,
    _key: &'a str,
    _status: Retrieval,
    _attempted: Option<&'a str>,
    _retrieved: Option<&'a str>,
    _error: Option<&'a str>,
    _received: &'a str,
}

#[derive(Deserialize)]
enum Retrieval {
    Pending,
    Retrieved,
    NotFound,
    Failed,
}

#[derive(Deserialize)]
pub struct Received<'a> {
    pub issuer: &'a str,
    pub app: &'a str,
    _event_id: &'a str,
    _key_hash: &'a str,
    pub receipt_id: &'a str,
    pub payment: Payment<'a>,
    pub recipient: &'a str,
    pub endpoint: Option<&'a str>,
    pub amount: Option<Amount<'a>>,
    _metadata_json: &'a str,
    _location: &'a str,
    pub retrieved_at: &'a str,
}

#[derive(Deserialize)]
pub struct Issued<'a> {
    pub peer: &'a str,
    pub app: &'a str,
    pub receipt_id: &'a str,
    _event_id: &'a str,
    pub payment: Payment<'a>,
    pub endpoint: Option<&'a str>,
    pub amount: Option<Amount<'a>>,
    _location: &'a str,
    _encrypted_receipt: &'a str,
    _access_json: &'a str,
    _status: Issuance,
    _outbound_id: Option<u64>,
    pub created_at: &'a str,
    _updated: &'a str,
    _stored: Option<&'a str>,
    _access_queued: Option<&'a str>,
    _error: Option<&'a str>,
}

#[derive(Deserialize)]
enum Issuance {
    PendingStorage,
    Stored,
    AccessQueued,
    Failed,
    AccessSent,
    AccessFailed,
}

#[derive(Deserialize)]
pub struct Payment<'a> {
    pub reference: &'a str,
    pub request: Option<&'a str>,
    pub period: Option<Period<'a>>,
}
