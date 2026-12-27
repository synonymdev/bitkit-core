//! Read saved contacts, blocks and payment history from Bitkit 3.2.
//! The wallet decides how to merge contacts. Payment history is display-only.

mod archive;
mod history;
mod notes;
mod proofs;
mod receipts;
mod requests;
mod shared;
pub use shared::fetch_legacy_paykit_state;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;

use thiserror::Error;
use zeroize::Zeroizing;

use super::pubky::parse_public_key;
pub use history::{LegacyPaykitPaymentAttempt, LegacyPaykitPaymentOutcome, LegacyPaykitReceipt};
use requests::Requests;
use LegacyPaykitBackupError::{IdentityMismatch, InvalidBackup, UnsupportedVersion};

// The shared state backing a 3.2 export is limited to 64 MiB.
const MAX_BACKUP_BYTES: usize = 64 * 1024 * 1024;

/// One snapshot. Absence never establishes that a peer is unblocked.
#[cfg_attr(test, derive(PartialEq))]
#[derive(uniffi::Record)]
pub struct LegacyPaykitBackup {
    /// Explicitly saved contacts, excluding all blocked peers.
    pub contacts: Vec<LegacyPaykitContact>,
    /// Raw z32 public keys, including blocks without a saved contact.
    pub blocked_public_keys: Vec<String>,
    /// What this wallet paid or tried to pay. No attempt may be dispatched from this data.
    pub payment_attempts: Vec<LegacyPaykitPaymentAttempt>,
    /// Previously retrieved receipts and locally issued receipt summaries.
    pub receipts: Vec<LegacyPaykitReceipt>,
}

/// A saved contact. Preserve newer personal edits in the wallet.
#[cfg_attr(test, derive(PartialEq))]
#[derive(uniffi::Record)]
pub struct LegacyPaykitContact {
    /// Raw z32 public key.
    pub public_key: String,
    /// Local name chosen by the user.
    pub label: Option<String>,
    /// Cached public profile name.
    pub display_name: Option<String>,
}

/// Keep the protected source and retry on failure. No error carries backup data.
#[derive(Debug, Error, PartialEq, Eq, uniffi::Error)]
pub enum LegacyPaykitBackupError {
    #[error("The Paykit backup cannot be read")]
    InvalidBackup,
    #[error("Unsupported Paykit backup version")]
    UnsupportedVersion,
    #[error("The Paykit backup identity could not be confirmed")]
    IdentityMismatch,
    #[error("The current Paykit state could not be read. Try again when online.")]
    StateUnavailable,
}

/// Read the hex `sdkState` from an authenticated Bitkit 3.2 backup or authorized export.
/// Pass the expected wallet identity independently, in raw z32 or app-key form.
/// The input contains secrets. Run off the UI thread and never log the input or the result.
#[uniffi::export]
pub fn read_legacy_paykit_backup(
    sdk_state_hex: String,
    expected_public_key: String,
) -> Result<LegacyPaykitBackup, LegacyPaykitBackupError> {
    let bytes = decode_hex(Zeroizing::new(sdk_state_hex))?;
    let owner = parse_public_key(&expected_public_key)
        .map_err(|_| IdentityMismatch)?
        .z32();
    let backup = archive::read(&bytes)?;
    if backup.identity.and_then(|(key, _)| key) != Some(owner.as_str())
        || backup
            .receipts
            .received
            .iter()
            .any(|r| r.recipient != owner)
    {
        return Err(IdentityMismatch);
    }
    project(
        backup.linked_peers,
        backup.contact_records,
        backup.accounting,
        backup.receipts,
        backup.outbound,
        backup.incoming,
        &owner,
    )
}

fn decode_hex(input: Zeroizing<String>) -> Result<Zeroizing<Vec<u8>>, LegacyPaykitBackupError> {
    if input.is_empty() || input.len() > MAX_BACKUP_BYTES * 2 || !input.len().is_multiple_of(2) {
        return Err(InvalidBackup);
    }
    let mut bytes = Zeroizing::new(vec![0u8; input.len() / 2]);
    hex::decode_to_slice(input.as_bytes(), &mut bytes).map_err(|_| InvalidBackup)?;
    Ok(bytes)
}

fn project(
    peers: Vec<archive::LinkedPeer<'_>>,
    records: Vec<archive::Contact<'_>>,
    accounting: Option<archive::Accounting<'_>>,
    receipts: archive::ReceiptHistory<'_>,
    outbound: archive::Messages<'_, archive::Outbound<'_>>,
    incoming: archive::Messages<'_, archive::Incoming<'_>>,
    owner: &str,
) -> Result<LegacyPaykitBackup, LegacyPaykitBackupError> {
    let blocked = blocked_peers(peers, owner)?;
    let contacts = saved_contacts(records, owner, &blocked)?;
    let mut payment_attempts = history::attempts(accounting, owner)?;
    let mut receipts = receipts::read(receipts, owner);
    let sent = Requests::new(outbound.requests);
    let received = Requests::new(incoming.requests);
    proofs::add(outbound.proofs, &received, &mut payment_attempts, owner);
    notes::add(&sent, &received, &mut payment_attempts, &mut receipts);
    Ok(LegacyPaykitBackup {
        contacts,
        blocked_public_keys: blocked.into_iter().map(str::to_owned).collect(),
        payment_attempts,
        receipts,
    })
}

fn blocked_peers<'a>(
    peers: Vec<archive::LinkedPeer<'a>>,
    owner: &str,
) -> Result<BTreeSet<&'a str>, LegacyPaykitBackupError> {
    let mut seen = BTreeSet::new();
    let mut blocked = BTreeSet::new();
    for peer in peers {
        validate_peer(peer.counterparty, owner)?;
        if !seen.insert(peer.counterparty) {
            return Err(InvalidBackup);
        }
        if matches!(peer.state, archive::PeerState::Blocked) {
            blocked.insert(peer.counterparty);
        }
    }
    Ok(blocked)
}

fn saved_contacts(
    records: Vec<archive::Contact<'_>>,
    owner: &str,
    blocked: &BTreeSet<&str>,
) -> Result<Vec<LegacyPaykitContact>, LegacyPaykitBackupError> {
    let mut seen = BTreeSet::new();
    let mut contacts = Vec::new();
    for record in records {
        validate_peer(record.public_key, owner)?;
        if !seen.insert(record.public_key) {
            return Err(InvalidBackup);
        }
        if !blocked.contains(record.public_key) {
            contacts.push(LegacyPaykitContact {
                public_key: record.public_key.to_owned(),
                label: display_text(record.label)?,
                display_name: display_text(record.profile.and_then(|p| p.display_name))?,
            });
        }
    }
    Ok(contacts)
}

fn display_text(value: Option<&str>) -> Result<Option<String>, LegacyPaykitBackupError> {
    if value.is_some_and(|s| s.chars().count() > 128 || s.chars().any(char::is_control)) {
        return Err(InvalidBackup);
    }
    Ok(value.map(str::to_owned))
}

fn validate_peer(key: &str, owner: &str) -> Result<(), LegacyPaykitBackupError> {
    if key == owner || parse_public_key(key).map_err(|_| InvalidBackup)?.z32() != key {
        return Err(InvalidBackup);
    }
    Ok(())
}
