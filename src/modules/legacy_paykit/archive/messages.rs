use std::{fmt, marker::PhantomData};

use serde::{
    de::{SeqAccess, Visitor},
    Deserialize, Deserializer,
};

use super::{Discard, Timestamp};

const REQUEST: &str = "paykit.payment_request";

/// A payment request as it was sent or received. It borrows from the state.
pub struct Request<'a> {
    pub peer: &'a str,
    pub json: &'a str,
}

/// The payment requests among the messages. The others are read one at a time
/// and dropped, like the rows of a [`Discard`].
pub struct Requests<'a, T>(pub Vec<Request<'a>>, PhantomData<T>);

impl<'de: 'a, 'a, T> Deserialize<'de> for Requests<'a, T>
where
    T: Deserialize<'de> + Into<Option<Request<'a>>>,
{
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_seq(Self(Vec::new(), PhantomData))
    }
}

impl<'de: 'a, 'a, T> Visitor<'de> for Requests<'a, T>
where
    T: Deserialize<'de> + Into<Option<Request<'a>>>,
{
    type Value = Self;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a sequence of messages")
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<Self, A::Error> {
        while let Some(message) = seq.next_element::<T>()? {
            let request: Option<Request<'a>> = message.into();
            self.0.extend(request);
        }
        Ok(self)
    }
}

impl<'a> From<Outbound<'a>> for Option<Request<'a>> {
    fn from(message: Outbound<'a>) -> Self {
        (message.kind == REQUEST).then_some(Request {
            peer: message.peer,
            json: message.json,
        })
    }
}

impl<'a> From<Incoming<'a>> for Option<Request<'a>> {
    fn from(message: Incoming<'a>) -> Self {
        let is_valid = matches!(message.status, ParseStatus::Valid);
        (is_valid && message.kind == Some(REQUEST)).then_some(Request {
            peer: message.peer,
            json: message.json,
        })
    }
}

#[derive(Deserialize)]
pub struct Outbound<'a> {
    _id: u64,
    peer: &'a str,
    _app: &'a str,
    kind: &'a str,
    json: &'a str,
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
    _id: u64,
    peer: &'a str,
    _batch: u64,
    json: &'a str,
    _version: Option<u32>,
    kind: Option<&'a str>,
    _app: Option<&'a str>,
    _known_kind: Option<&'a str>,
    status: ParseStatus,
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
