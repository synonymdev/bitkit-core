use serde::Deserialize;

use super::{Discard, Timestamp};

#[derive(Deserialize)]
pub(super) struct Outbound<'a> {
    _id: u64,
    _peer: &'a str,
    _app: &'a str,
    _kind: &'a str,
    _json: &'a str,
    _status: OutboundStatus,
    _attempts: u32,
    _created: Timestamp,
    _updated: Timestamp,
    _last_attempt: Option<Timestamp>,
    _sent: Option<Timestamp>,
    _confirmed: Option<Timestamp>,
    _error: Option<&'a str>,
    _prepared_send: Option<(&'a str, &'a [u8])>,
}

#[derive(Deserialize)]
enum OutboundStatus {
    Pending,
    Sending,
    Sent,
    Failed,
    Invalid,
    RecoveryRequired,
    Superseded,
}

#[derive(Deserialize)]
pub struct Incoming<'a> {
    pub id: u64,
    pub peer: &'a str,
    pub batch: u64,
    pub json: &'a str,
    pub version: Option<u32>,
    pub kind: Option<&'a str>,
    pub app: Option<&'a str>,
    pub known_kind: Option<&'a str>,
    pub status: ParseStatus,
    _error: Option<&'a str>,
    _received: Timestamp,
}

#[derive(Deserialize)]
pub enum ParseStatus {
    Valid,
    MalformedRecognized,
    UnknownKind,
    InvalidJson,
}

#[derive(Deserialize)]
pub struct Dedup<'a> {
    pub peer: &'a str,
    pub event_id: &'a str,
    pub kind: &'a str,
    pub payload_hash: &'a str,
    pub first: u64,
    _duplicates: Discard<u64>,
    _conflicts: Discard<u64>,
}
