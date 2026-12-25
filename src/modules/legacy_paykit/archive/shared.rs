//! Bitkit 3.2's encrypted state stores maps, unlike the exported backup.
//! Check the keys before using their values, especially the denial records.
use super::{
    accounting::Accounting, messages, receipts::Access, Contact, Cursor, Discard, Endpoint,
    Incoming, Intake, InvalidBackup, Issued, LegacyPaykitBackupError, Link, LinkedPeer, Outbound,
    ReceiptHistory, Received, Requests, Reservation, Timestamp, UnsupportedVersion,
};
use serde::Deserialize;

type Pair<'a> = (&'a str, &'a str);
type Capabilities = (bool, bool, bool, bool);
type Lease<'a> = (&'a str, u64, Timestamp, Timestamp);
type Claim<'a> = (&'a str, &'a str, &'a str, Timestamp);

// Postcard represents a map as a length followed by consecutive key/value pairs.
// Discard operational records during decoding. No operation may run from this input.
#[derive(Deserialize)]
struct State<'a> {
    #[serde(borrow)]
    noise_public_key: Option<&'a str>,
    accounting: Option<Accounting<'a>>,
    identity: Option<(Option<&'a str>, Timestamp)>,
    peers: Vec<(&'a str, LinkedPeer<'a>)>,
    contacts: Vec<(&'a str, Contact<'a>)>,
    _authorized: Discard<(&'a str, Discard<(&'a str, Capabilities)>)>,
    _registered: Discard<&'a str>,
    _capabilities: Discard<(&'a str, Capabilities)>,
    _retired: Discard<&'a str>,
    _endpoints: Discard<(Pair<'a>, Endpoint<'a>)>,
    _reservations: Discard<((&'a str, &'a str, &'a str), Reservation<'a>)>,
    _links: Discard<(&'a str, Link<'a>)>,
    _link_leases: Discard<(&'a str, Lease<'a>)>,
    _next_link_lease: u64,
    _app_leases: Discard<(&'a str, Lease<'a>)>,
    _next_app_lease: u64,
    _claims: Discard<(Pair<'a>, Claim<'a>)>,
    requests_sent: Requests<'a, Outbound<'a>>,
    _next_outbound: u64,
    requests_received: Requests<'a, Incoming<'a>>,
    _next_batch: u64,
    _next_item: u64,
    _dedup: Discard<(Pair<'a>, messages::Dedup<'a>)>,
    _access: Discard<(Pair<'a>, Access<'a>)>,
    received: Vec<(Pair<'a>, Received<'a>)>,
    issued: Vec<(Pair<'a>, Issued<'a>)>,
    _cursors: Discard<(&'a str, Cursor<'a>)>,
    _intake: Discard<(&'a str, Intake<'a>)>,
    _supervisor: Option<(u64, Timestamp, Timestamp)>,
    _next_supervisor: u64,
    _capacity: Option<usize>,
    _admitted: Discard<Pair<'a>>,
}

// Contact and block duplicates are checked by the common reader.
fn values<K: Eq, T>(
    rows: Vec<(K, T)>,
    key: impl Fn(&T) -> K,
) -> Result<Vec<T>, LegacyPaykitBackupError> {
    rows.into_iter()
        .map(|(stored, row)| {
            if key(&row) != stored {
                return Err(InvalidBackup);
            }
            Ok(row)
        })
        .collect()
}

pub(in super::super) fn read(
    bytes: &[u8],
    owner: &str,
    noise_key: &str,
) -> Result<super::super::LegacyPaykitBackup, LegacyPaykitBackupError> {
    let (version, input) = postcard::take_from_bytes::<u32>(bytes).map_err(|_| InvalidBackup)?;
    if version != 4 {
        return Err(UnsupportedVersion);
    }
    let (state, rest) = postcard::take_from_bytes::<State>(input).map_err(|_| InvalidBackup)?;
    if !rest.is_empty() {
        return Err(InvalidBackup);
    }
    if state.identity.and_then(|(key, _)| key) != Some(owner)
        || state.noise_public_key != Some(noise_key)
        || state.received.iter().any(|(_, r)| r.recipient != owner)
    {
        return Err(LegacyPaykitBackupError::IdentityMismatch);
    }
    let receipts = ReceiptHistory {
        received: state
            .received
            .into_iter()
            .filter_map(|(key, r)| (key == (r.issuer, r.receipt_id)).then_some(r))
            .collect(),
        issued: state
            .issued
            .into_iter()
            .filter_map(|(key, r)| (key == (r.peer, r.receipt_id)).then_some(r))
            .collect(),
    };
    super::super::project(
        values(state.peers, |r| r.counterparty)?,
        values(state.contacts, |r| r.public_key)?,
        state.accounting,
        receipts,
        state
            .requests_sent
            .0
            .into_iter()
            .chain(state.requests_received.0),
        owner,
    )
}

#[cfg(test)]
#[test]
fn test_shared_state_keys_match_their_records() {
    assert_eq!(values(vec![(1, 1)], |v| *v).unwrap(), vec![1]);
    assert_eq!(values(vec![(2, 1)], |v| *v), Err(InvalidBackup));
}
