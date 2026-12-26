//! Frozen positional postcard layout written by both 3.2 SDK builds.
//! Underscored fields must be consumed in order, even when nothing is kept.

mod accounting;
mod messages;
mod receipts;
pub(super) mod shared;

use std::{fmt, marker::PhantomData};

use chrono::{DateTime, Utc};
use serde::{
    de::{SeqAccess, Visitor},
    Deserialize, Deserializer,
};

use super::{InvalidBackup, LegacyPaykitBackupError, UnsupportedVersion};
pub(super) use accounting::{Accounting, ExecutionStatus};
pub(super) use messages::Request;
use messages::{Incoming, Outbound, Requests};
pub(super) use receipts::{Issued, Payment, ReceiptHistory, Received};

type Timestamp = DateTime<Utc>;
type Period<'a> = (&'a str, &'a str);
type Amount<'a> = (&'a str, &'a str);

pub(super) fn read(bytes: &[u8]) -> Result<Backup<'_>, LegacyPaykitBackupError> {
    let (version, bytes) = postcard::take_from_bytes::<u32>(bytes).map_err(|_| InvalidBackup)?;
    if version != 2 {
        return Err(UnsupportedVersion);
    }
    let (backup, rest) = postcard::take_from_bytes::<Backup>(bytes).map_err(|_| InvalidBackup)?;
    if !rest.is_empty() || backup.version != version {
        return Err(InvalidBackup);
    }
    Ok(backup)
}

#[derive(Deserialize)]
pub(super) struct Backup<'a> {
    #[serde(borrow)]
    _noise_public_key: Option<&'a str>,
    pub accounting: Option<Accounting<'a>>,
    version: u32,
    pub identity: Option<(Option<&'a str>, Timestamp)>,
    pub linked_peers: Vec<LinkedPeer<'a>>,
    pub contact_records: Vec<Contact<'a>>,
    _retired_apps: Discard<&'a str>,
    _endpoints: Discard<Endpoint<'a>>,
    _reservations: Discard<Reservation<'a>>,
    _execution_claims: Discard<(&'a str, &'a str, &'a str, Timestamp)>,
    _links: Discard<Link<'a>>,
    pub requests_sent: Requests<'a, Outbound<'a>>,
    pub requests_received: Requests<'a, Incoming<'a>>,
    _dedup: Discard<messages::Dedup<'a>>,
    _access: Discard<receipts::Access<'a>>,
    pub receipts: ReceiptHistory<'a>,
    _next_outbound: u64,
    _next_batch: u64,
    _next_item: u64,
    _cursors: Discard<Cursor<'a>>,
    _intake: Discard<Intake<'a>>,
}

#[derive(Deserialize)]
#[serde(from = "StoredPeer<'a>")]
pub(super) struct LinkedPeer<'a> {
    pub counterparty: &'a str,
    pub state: PeerState,
}

// Drop authorization and recovery metadata as each row is decoded.
impl<'a> From<StoredPeer<'a>> for LinkedPeer<'a> {
    fn from(row: StoredPeer<'a>) -> Self {
        Self {
            counterparty: row.counterparty,
            state: row.state,
        }
    }
}

#[derive(Deserialize)]
struct StoredPeer<'a> {
    _authorization: Option<Authorization<'a>>,
    counterparty: &'a str,
    state: PeerState,
    _last_sync: Option<Timestamp>,
    _last_receive: Option<Timestamp>,
    _failures: u32,
    _local_recovery_id: Option<&'a str>,
    _local_marker_created: Option<Timestamp>,
    _local_marker_error: Option<&'a str>,
    _remote_recovery_id: Option<&'a str>,
    _remote_marker_observed: Option<Timestamp>,
}

#[derive(Deserialize)]
struct Authorization<'a> {
    _version: u8,
    _kind: &'a str,
    _owner: pubky::PublicKey,
    _noise_public_key: pubky::PublicKey,
    _static_public_key: &'a str,
    _generation: u64,
    _signature: &'a str,
}

#[derive(Deserialize)]
pub(super) enum PeerState {
    NotLinked,
    Linking,
    Linked,
    RecoveryRequired,
    Blocked,
}

#[derive(Deserialize)]
pub(super) struct Contact<'a> {
    pub public_key: &'a str,
    pub label: Option<&'a str>,
    pub profile: Option<Profile<'a>>,
    _profile_fetched: Option<Timestamp>,
    _created: Timestamp,
    _updated: Timestamp,
    _publication: PublicationStatus,
    _published: Option<Timestamp>,
    _removed: Option<Timestamp>,
    _error: Option<&'a str>,
}

#[derive(Deserialize)]
pub(super) struct Profile<'a> {
    #[serde(borrow)]
    pub display_name: Option<&'a str>,
    _image: Option<&'a str>,
    _extra_json: Option<&'a str>,
}

#[derive(Deserialize)]
enum PublicationStatus {
    NotPublished,
    PendingPublication,
    Published,
    PendingRemoval,
    Removed,
    Failed,
}

#[derive(Deserialize)]
struct Endpoint<'a> {
    _app: &'a str,
    _identifier: &'a str,
    _payload: Option<&'a str>,
    _status: PublicationStatus,
    _updated: Timestamp,
    _error: Option<&'a str>,
}

#[derive(Deserialize)]
struct Reservation<'a> {
    _id: &'a str,
    _counterparty: &'a str,
    _app: &'a str,
    _identifier: &'a str,
    _hash: &'a str,
    _outbound: u64,
    // A postcard map and a sequence of key-value pairs have the same encoding.
    _attribution: Discard<(&'a str, &'a str)>,
    _expires: Option<Timestamp>,
    _cancellation_started: Option<Timestamp>,
    _created: Timestamp,
}

#[derive(Deserialize)]
struct Link<'a> {
    _peer: &'a str,
    _snapshot: Option<&'a [u8]>,
    _handshake: Option<&'a [u8]>,
    _role: Option<HandshakeRole>,
    _generation: u64,
    _checkpoint: Timestamp,
}

#[derive(Deserialize)]
enum HandshakeRole {
    Initiator,
    Responder,
}

type Cursor<'a> = (&'a str, &'a str, u64);

#[derive(Deserialize)]
struct Intake<'a> {
    _peer: &'a str,
    _generation: u64,
    _packets: Discard<Packet<'a>>,
    _cancelled_through: Option<u64>,
}

#[derive(Deserialize)]
struct Packet<'a> {
    _peer: &'a str,
    _generation: u64,
    _counter: u64,
    _ciphertext: &'a [u8],
    _source: Option<Cursor<'a>>,
    _buffered: Timestamp,
}

// Postcard needs the exact field types even to skip a record. Read one at a time
// so discarded queues and key material never become an owned collection.
struct Discard<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Discard<T> {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_seq(Self(PhantomData))
    }
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for Discard<T> {
    type Value = Self;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a sequence of backup records")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<T>()?.is_some() {}
        Ok(self)
    }
}
