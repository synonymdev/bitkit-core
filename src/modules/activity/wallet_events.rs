//! Applies the events of an `OnchainWallet` to the on-chain activities.

use rusqlite::{OptionalExtension, Transaction};

use super::{ActivityDB, ActivityError, OnchainActivity, PaymentType};
use crate::modules::onchain_wallet::{
    OnchainEventTransaction, OnchainWalletEvent, OnchainWalletEventKind,
};

/// The address of an activity whose address is not known.
const NO_ADDRESS: &str = "Loading...";

fn failed(what: &'static str) -> impl Fn(rusqlite::Error) -> ActivityError {
    move |e| ActivityError::DataError {
        error_details: format!("Failed to {what}: {e}"),
    }
}

impl ActivityDB {
    /// Applies `events`, in order, to the activities of `wallet_id` in one transaction, and
    /// returns the ids of the activities it created.
    ///
    /// Applying an event again changes nothing more, so the app can stop between this call
    /// and acknowledging the events, and apply the same events again.
    ///
    /// An activity is found by its txid, whatever its id, and keeps its id, contact, tags,
    /// transfer flag, channel, transfer txid, seen time, boost list, a fee rate it has and
    /// a value larger than the event's. The value and address of one that came in are not
    /// kept when the transaction turns out to be the wallet's own. A new one has the txid as its id and takes the
    /// pre-activity metadata of its address or txid. When another transaction's activity
    /// already has that id, no activity is made.
    ///
    /// Only a database error or a blank wallet id fails the call: nothing an activity
    /// holds does.
    pub fn apply_onchain_wallet_events(
        &mut self,
        wallet_id: &str,
        events: &[OnchainWalletEvent],
    ) -> Result<Vec<String>, ActivityError> {
        let wallet_id = Self::normalize_wallet_id(wallet_id)?;
        let tx = self
            .conn
            .transaction()
            .map_err(failed("start transaction"))?;
        let mut created = Vec::new();
        for event in events {
            match &event.kind {
                OnchainWalletEventKind::Received { transaction } => {
                    if Self::apply_found(&tx, &wallet_id, &event.txid, transaction, None)? {
                        created.push(event.txid.clone());
                    }
                }
                OnchainWalletEventKind::Confirmed {
                    transaction,
                    block_time,
                    ..
                } => {
                    let confirmed = Some((*block_time).max(1));
                    if Self::apply_found(&tx, &wallet_id, &event.txid, transaction, confirmed)? {
                        created.push(event.txid.clone());
                    }
                }
                OnchainWalletEventKind::Replaced { conflicts } => {
                    Self::apply_replaced(&tx, &wallet_id, &event.txid, conflicts)?;
                }
                OnchainWalletEventKind::Reorged => Self::set_onchain_by_tx_id(
                    &tx,
                    &wallet_id,
                    &event.txid,
                    "confirmed = 0, confirm_timestamp = NULL",
                )?,
                OnchainWalletEventKind::Evicted => {
                    Self::set_onchain_by_tx_id(&tx, &wallet_id, &event.txid, "does_exist = 0")?
                }
            }
        }
        tx.commit().map_err(failed("commit transaction"))?;
        Ok(created)
    }

    /// A transaction the wallet lists: unconfirmed, or in a block of time `confirmed`.
    /// Returns whether its activity is new.
    fn apply_found(
        tx: &Transaction<'_>,
        wallet_id: &str,
        txid: &str,
        found: &OnchainEventTransaction,
        confirmed: Option<u64>,
    ) -> Result<bool, ActivityError> {
        let json = |what: &'static str, e: serde_json::Error| ActivityError::DataError {
            error_details: format!("Failed to serialize {what}: {e}"),
        };
        let existing = Self::onchain_activity_by_tx_id(tx, wallet_id, txid)?;
        // A payment whose address type or account was turned off since: the event counts only
        // what the app still sees, the change. The payment stays what it was. One that paid
        // nobody else moved the coins to where the app sees them, and has come in now.
        let half_seen = found.amount_sats >= 0
            && existing.as_ref().is_some_and(|activity| {
                activity.tx_type == PaymentType::Sent
                    && (activity.value > 0 || activity.is_transfer)
            });
        if !half_seen {
            tx.execute(
                "INSERT OR REPLACE INTO transaction_details
                (wallet_id, tx_id, amount_sats, inputs, outputs) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    wallet_id,
                    txid,
                    found.amount_sats,
                    serde_json::to_string(&found.inputs).map_err(|e| json("inputs", e))?,
                    serde_json::to_string(&found.outputs).map_err(|e| json("outputs", e))?,
                ],
            )
            .map_err(failed("store transaction details"))?;
        }

        if existing.is_none() {
            // An activity of another transaction has this txid as its id: the one React
            // Native made for a CPFP, with the parent's txid as id and the child's as txid.
            // It follows the child, so the parent's events leave it alone.
            let taken: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM activities WHERE wallet_id = ?1 AND id = ?2",
                    rusqlite::params![wallet_id, txid],
                    |row| row.get(0),
                )
                .optional()
                .map_err(failed("find an activity"))?;
            if taken.is_some() || txid.trim().is_empty() {
                return Ok(false);
            }
        }
        let sent = found.amount_sats < 0;
        // As ldk-node counted, so that an activity an app made from its payments keeps its
        // numbers: a payment's value is what left the wallet less the fee, which is nothing
        // for a payment to the wallet itself, and an unknown fee counts as none. A fee the
        // activity has stands in for one the event does not know.
        let fee = found
            .fee_sats
            .unwrap_or(existing.as_ref().map_or(0, |activity| activity.fee));
        let value = match half_seen {
            true => 0,
            false => found
                .amount_sats
                .unsigned_abs()
                .saturating_sub(if sent { fee } else { 0 }),
        };
        // The entry React Native made for the CPFP of an incoming payment stays incoming:
        // its child pays the wallet itself, which counts as sent. No other activity has an
        // id that is not its txid.
        let boosted_incoming = existing.as_ref().is_some_and(|activity| {
            activity.id != txid && activity.tx_type == PaymentType::Received
        });
        // A larger stored value stays: the app wrote it, for a channel's transaction. The
        // exceptions are the value this function stored while the fee was not known, and what
        // came in with a transaction that turns out to be the wallet's own.
        let stored_value = existing
            .as_ref()
            .filter(|activity| {
                let was_sent = activity.tx_type == PaymentType::Sent || boosted_incoming;
                let with_fee = activity.fee == 0 && activity.value == value + fee;
                !sent || activity.is_transfer || (was_sent && !with_fee)
            })
            .map_or(0, |activity| activity.value);
        let known_address = |activity: &OnchainActivity| {
            Some(activity.address.clone()).filter(|address| address != NO_ADDRESS)
        };
        let stored_address = existing.as_ref().and_then(known_address);
        // An address the activity has stays: the app stored the one it paid, or the one
        // of a channel's transaction. One that came in has the wallet's own address, which is
        // that of the change when the transaction turns out to be a payment.
        let own_address = sent
            && !boosted_incoming
            && existing.as_ref().is_some_and(|activity| {
                activity.tx_type == PaymentType::Received && !activity.is_transfer
            });
        let found_address = found.address.clone().filter(|_| !half_seen);
        let address = match own_address {
            true => found_address.or(stored_address),
            false => stored_address.or(found_address),
        };
        let seen = existing
            .as_ref()
            .map_or(found.first_seen, |activity| activity.timestamp);
        let was = |get: fn(&OnchainActivity) -> bool| existing.as_ref().is_some_and(get);
        let activity = OnchainActivity {
            wallet_id: wallet_id.to_string(),
            id: existing
                .as_ref()
                .map_or_else(|| txid.to_string(), |activity| activity.id.clone()),
            tx_type: if half_seen || (sent && !boosted_incoming) {
                PaymentType::Sent
            } else {
                PaymentType::Received
            },
            tx_id: txid.to_string(),
            value: value.max(stored_value),
            fee,
            // sat/vB. The write keeps a rate the activity already has.
            fee_rate: found
                .fee_rate
                .map_or(1, |rate| (rate.sat_per_kwu / 250).max(1)),
            address: address.unwrap_or_else(|| NO_ADDRESS.to_string()),
            confirmed: confirmed.is_some(),
            timestamp: confirmed.map_or(seen, |at| at.min(seen)).max(1),
            is_boosted: was(|activity| activity.is_boosted),
            boost_tx_ids: existing
                .as_ref()
                .map(|activity| activity.boost_tx_ids.clone())
                .unwrap_or_default(),
            is_transfer: was(|activity| activity.is_transfer),
            does_exist: true,
            confirm_timestamp: confirmed,
            channel_id: existing.as_ref().and_then(|a| a.channel_id.clone()),
            transfer_tx_id: existing.as_ref().and_then(|a| a.transfer_tx_id.clone()),
            contact: None,
            created_at: None,
            updated_at: None,
            seen_at: None,
        };
        Self::upsert_onchain_in_transaction(tx, &activity, true)
    }

    /// `txid` left the wallet's list for `conflicts`: its activity does not exist any more,
    /// and each replacement that has an activity is linked to it and takes over its contact
    /// and tags, once.
    fn apply_replaced(
        tx: &Transaction<'_>,
        wallet_id: &str,
        txid: &str,
        conflicts: &[String],
    ) -> Result<(), ActivityError> {
        Self::set_onchain_by_tx_id(tx, wallet_id, txid, "does_exist = 0, is_boosted = 0")?;
        let replaced = Self::onchain_activity_by_tx_id(tx, wallet_id, txid)?;
        for conflict in conflicts {
            let Some(replacement) = Self::onchain_activity_by_tx_id(tx, wallet_id, conflict)?
            else {
                continue;
            };
            if replacement.boost_tx_ids.iter().any(|boost| boost == txid) {
                continue;
            }
            let mut boost_tx_ids = replacement.boost_tx_ids.clone();
            boost_tx_ids.push(txid.to_string());
            tx.execute(
                "UPDATE onchain_activity SET is_boosted = 1, boost_tx_ids = ?3
                 WHERE wallet_id = ?1 AND id = ?2",
                rusqlite::params![wallet_id, &replacement.id, boost_tx_ids.join(",")],
            )
            .map_err(failed("link a replacement"))?;
            let contact = replaced.as_ref().and_then(|old| old.contact.as_ref());
            tx.execute(
                "UPDATE activities SET contact = COALESCE(contact, ?3)
                 WHERE wallet_id = ?1 AND id = ?2",
                rusqlite::params![wallet_id, &replacement.id, contact],
            )
            .map_err(failed("link a replacement"))?;
            if let Some(replaced) = &replaced {
                tx.execute(
                    "INSERT OR IGNORE INTO activity_tags (wallet_id, activity_id, tag)
                     SELECT wallet_id, ?3, tag FROM activity_tags
                     WHERE wallet_id = ?1 AND activity_id = ?2",
                    rusqlite::params![wallet_id, &replaced.id, &replacement.id],
                )
                .map_err(failed("copy tags to a replacement"))?;
            }
        }
        Ok(())
    }

    /// Sets columns of the on-chain activity of `txid`, when there is one.
    fn set_onchain_by_tx_id(
        tx: &Transaction<'_>,
        wallet_id: &str,
        txid: &str,
        set: &'static str,
    ) -> Result<(), ActivityError> {
        let id: Option<String> = tx
            .query_row(
                "SELECT id FROM onchain_activity WHERE wallet_id = ?1 AND tx_id = ?2",
                rusqlite::params![wallet_id, txid],
                |row| row.get(0),
            )
            .optional()
            .map_err(failed("find an activity"))?;
        let Some(id) = id else {
            return Ok(());
        };
        tx.execute(
            &format!("UPDATE onchain_activity SET {set} WHERE wallet_id = ?1 AND id = ?2"),
            rusqlite::params![wallet_id, &id],
        )
        .map_err(failed("update an activity"))?;
        // The trigger on this table stamps the change.
        tx.execute(
            "UPDATE activities SET id = id WHERE wallet_id = ?1 AND id = ?2",
            rusqlite::params![wallet_id, &id],
        )
        .map_err(failed("update an activity"))?;
        Ok(())
    }
}
