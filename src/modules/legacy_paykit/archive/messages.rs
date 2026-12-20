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
pub(super) struct Incoming<'a> {
    _id: u64,
    _peer: &'a str,
    _batch: u64,
    _json: &'a str,
    _version: Option<u32>,
    _kind: Option<&'a str>,
    _app: Option<&'a str>,
    _known_kind: Option<&'a str>,
    _status: ParseStatus,
    _error: Option<&'a str>,
    _received: &'a str,
}

#[derive(Deserialize)]
enum ParseStatus {
    Valid,
    MalformedRecognized,
    UnknownKind,
    InvalidJson,
}

#[derive(Deserialize)]
pub(super) struct Dedup<'a> {
    _peer: &'a str,
    _event_id: &'a str,
    _kind: &'a str,
    _payload_hash: &'a str,
    _first: u64,
    _duplicates: Discard<u64>,
    _conflicts: Discard<u64>,
}
