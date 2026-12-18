use serde::Deserialize;

use super::{messages, Amount, Period, Timestamp};

#[derive(Deserialize)]
pub struct ReceiptHistory<'a> {
    #[serde(borrow)]
    pub stream: Vec<messages::Incoming<'a>>,
    pub dedup: Vec<messages::Dedup<'a>>,
    pub access: Vec<Access<'a>>,
    pub received: Vec<Received<'a>>,
    pub issued: Vec<Issued<'a>>,
}

#[derive(Deserialize)]
pub struct Access<'a> {
    pub peer: &'a str,
    pub app: &'a str,
    pub authorized: bool,
    pub stream_id: u64,
    pub batch_id: u64,
    pub event_id: &'a str,
    pub receipt_id: &'a str,
    pub payment: Payment<'a>,
    pub location: &'a str,
    pub key: &'a str,
    pub status: Retrieval,
    _attempted: Option<Timestamp>,
    _retrieved: Option<Timestamp>,
    _error: Option<&'a str>,
    _received: Timestamp,
}

#[derive(Deserialize)]
pub enum Retrieval {
    Pending,
    Retrieved,
    NotFound,
    Failed,
}

#[derive(Deserialize)]
pub struct Received<'a> {
    pub issuer: &'a str,
    pub app: &'a str,
    pub event_id: &'a str,
    pub key_hash: &'a str,
    pub receipt_id: &'a str,
    pub payment: Payment<'a>,
    pub recipient: &'a str,
    pub endpoint: Option<&'a str>,
    pub amount: Option<Amount<'a>>,
    _metadata_json: &'a str,
    pub location: &'a str,
    pub retrieved_at: Timestamp,
}

#[derive(Deserialize)]
pub struct Issued<'a> {
    pub peer: &'a str,
    pub app: &'a str,
    pub receipt_id: &'a str,
    pub event_id: &'a str,
    pub payment: Payment<'a>,
    pub endpoint: Option<&'a str>,
    pub amount: Option<Amount<'a>>,
    pub location: &'a str,
    _encrypted_receipt: &'a str,
    pub access_json: &'a str,
    _status: Issuance,
    _outbound_id: Option<u64>,
    pub created_at: Timestamp,
    _updated: Timestamp,
    _stored: Option<Timestamp>,
    _access_queued: Option<Timestamp>,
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

#[derive(Deserialize, PartialEq, Eq)]
pub struct Payment<'a> {
    pub reference: &'a str,
    pub request: Option<&'a str>,
    pub period: Option<Period<'a>>,
}
