use std::{fmt, marker::PhantomData};

use serde::{
    de::{SeqAccess, Visitor},
    Deserialize, Deserializer,
};

use super::{Discard, Timestamp};

const REQUEST: &str = "paykit.payment_request";
const PROOF: &str = "paykit.payment_proof";
const APP: &str = "bitkit";

/// A payment request as it was sent or received. It borrows from the state.
pub struct Request<'a> {
    pub peer: &'a str,
    pub json: &'a str,
}

/// What this wallet sent to a payee once it had paid.
pub struct Proof<'a> {
    pub peer: &'a str,
    pub json: &'a str,
    /// When it was written, however often it was sent.
    pub created_at: Timestamp,
}

pub enum Message<'a> {
    Request(Request<'a>),
    Proof(Proof<'a>),
    Other,
}

/// The payment requests among the messages, and the proofs this wallet sent.
/// The others are read one at a time and dropped, like the rows of a [`Discard`].
pub struct Messages<'a, T> {
    pub requests: Vec<Request<'a>>,
    pub proofs: Vec<Proof<'a>>,
    _stored: PhantomData<T>,
}

impl<'de: 'a, 'a, T> Deserialize<'de> for Messages<'a, T>
where
    T: Deserialize<'de> + Into<Message<'a>>,
{
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_seq(Self {
            requests: Vec::new(),
            proofs: Vec::new(),
            _stored: PhantomData,
        })
    }
}

impl<'de: 'a, 'a, T> Visitor<'de> for Messages<'a, T>
where
    T: Deserialize<'de> + Into<Message<'a>>,
{
    type Value = Self;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a sequence of messages")
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<Self, A::Error> {
        while let Some(message) = seq.next_element::<T>()? {
            match message.into() {
                Message::Request(request) => self.requests.push(request),
                Message::Proof(proof) => self.proofs.push(proof),
                Message::Other => {}
            }
        }
        Ok(self)
    }
}

impl<'a> From<Outbound<'a>> for Message<'a> {
    fn from(message: Outbound<'a>) -> Self {
        let Outbound { peer, json, .. } = message;
        // Bitkit 3.2 didn't count these two either.
        let is_void = matches!(
            message.status,
            OutboundStatus::Invalid | OutboundStatus::Superseded
        );
        match message.kind {
            REQUEST => Self::Request(Request { peer, json }),
            PROOF if message.app == APP && !is_void => Self::Proof(Proof {
                peer,
                json,
                created_at: message.created,
            }),
            _ => Self::Other,
        }
    }
}

impl<'a> From<Incoming<'a>> for Message<'a> {
    // Only the proofs this wallet sent tell of its own payments.
    fn from(message: Incoming<'a>) -> Self {
        let Incoming { peer, json, .. } = message;
        let is_valid = matches!(message.status, ParseStatus::Valid);
        if is_valid && message.kind == Some(REQUEST) {
            Self::Request(Request { peer, json })
        } else {
            Self::Other
        }
    }
}

#[derive(Deserialize)]
pub struct Outbound<'a> {
    _id: u64,
    peer: &'a str,
    app: &'a str,
    kind: &'a str,
    json: &'a str,
    status: OutboundStatus,
    _attempts: u32,
    created: Timestamp,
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
