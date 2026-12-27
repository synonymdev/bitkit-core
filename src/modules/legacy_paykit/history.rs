use std::collections::HashSet;

use chrono::{DateTime, SecondsFormat, Utc};
use uuid::{Uuid, Variant};

use super::{archive, validate_peer, IdentityMismatch, InvalidBackup, LegacyPaykitBackupError};

/// A payment this wallet made or tried to make: an attempt in its accounting ledger or,
/// where that has none, a proof it sent to the payee.
#[cfg_attr(test, derive(PartialEq))]
#[derive(uniffi::Record)]
pub struct LegacyPaykitPaymentAttempt {
    pub counterparty: String,
    pub payment_request_id: String,
    pub period_starts_at: Option<String>,
    pub period_ends_at: Option<String>,
    /// Identifier of the attempt or proof. It does not establish a wallet transaction match.
    pub attempt_id: String,
    pub amount: String,
    pub asset: String,
    /// When the payment started, or its proof was written.
    pub admitted_at: String,
    pub outcome: LegacyPaykitPaymentOutcome,
    /// Whether an Allowance started it, not the user.
    pub is_automatic: bool,
    /// What the payee wrote the request is for, or the name of the subscription.
    pub note: Option<String>,
}

/// Last recorded outcome. All nonterminal states require independent wallet evidence.
#[derive(uniffi::Enum, PartialEq, Eq)]
pub enum LegacyPaykitPaymentOutcome {
    Unresolved,
    Succeeded,
    Failed,
}

/// Previously retrieved receipt or locally prepared summary. Neither proves settlement.
#[cfg_attr(test, derive(PartialEq))]
#[derive(uniffi::Record)]
pub struct LegacyPaykitReceipt {
    pub counterparty: String,
    pub app_id: String,
    pub receipt_id: String,
    pub payment_reference: String,
    pub payment_request_id: Option<String>,
    pub period_starts_at: Option<String>,
    pub period_ends_at: Option<String>,
    pub payment_endpoint_identifier: Option<String>,
    pub amount: Option<String>,
    pub asset: Option<String>,
    /// Local preparation does not imply that the receipt was delivered.
    pub prepared_locally: bool,
    /// Time of local preparation or successful retrieval.
    pub recorded_at: String,
    /// What the payee wrote the request is for, or the name of the subscription.
    pub note: Option<String>,
}

pub(super) fn attempts(
    accounting: Option<archive::Accounting<'_>>,
    owner: &str,
) -> Result<Vec<LegacyPaykitPaymentAttempt>, LegacyPaykitBackupError> {
    let Some(accounting) = accounting else {
        return Ok(Vec::new());
    };
    let mut occurrences = HashSet::new();
    let mut seen = HashSet::new();
    let mut attempts = Vec::new();
    for record in accounting.occurrences {
        if record.scope.owner != owner {
            return Err(IdentityMismatch);
        }
        validate_peer(record.scope.counterparty, owner)?;
        let key = (
            record.scope.counterparty,
            record.scope.request_id,
            record.billing_period,
        );
        if !canonical_id(record.scope.request_id)
            || !occurrences.insert(key)
            || record
                .billing_period
                .is_some_and(|(start, end)| start >= end)
        {
            return Err(InvalidBackup);
        }
        let mut has_live_attempt = false;
        for attempt in record.attempts {
            if !canonical_id(attempt.attempt_id) || !seen.insert(attempt.attempt_id) {
                return Err(InvalidBackup);
            }
            if !matches!(attempt.status, archive::ExecutionStatus::Failed) {
                if has_live_attempt {
                    return Err(InvalidBackup);
                }
                has_live_attempt = true;
            }
            validate_amount(attempt.amount)?;
            attempts.push(LegacyPaykitPaymentAttempt {
                counterparty: record.scope.counterparty.to_owned(),
                payment_request_id: record.scope.request_id.to_owned(),
                period_starts_at: record.billing_period.map(|p| timestamp(p.0)),
                period_ends_at: record.billing_period.map(|p| timestamp(p.1)),
                attempt_id: attempt.attempt_id.to_owned(),
                amount: attempt.amount.0.to_owned(),
                asset: attempt.amount.1.to_owned(),
                admitted_at: timestamp(attempt.admitted_at),
                is_automatic: attempt.is_automatic(),
                outcome: attempt.status.into(),
                note: None,
            });
        }
    }
    Ok(attempts)
}

pub(super) fn canonical_id(value: &str) -> bool {
    Uuid::try_parse(value).is_ok_and(|id| {
        id.get_version_num() == 4 && id.get_variant() == Variant::RFC4122 && id.to_string() == value
    })
}

pub(super) fn validate_amount(
    (amount, asset): (&str, &str),
) -> Result<(), LegacyPaykitBackupError> {
    let mut parts = amount.split('.');
    if amount.is_empty()
        || amount == "."
        || !parts
            .by_ref()
            .take(2)
            .all(|part| part.bytes().all(|b| b.is_ascii_digit()))
        || parts.next().is_some()
        || asset.is_empty()
        || asset.chars().any(char::is_control)
    {
        return Err(InvalidBackup);
    }
    Ok(())
}

impl From<archive::ExecutionStatus> for LegacyPaykitPaymentOutcome {
    fn from(status: archive::ExecutionStatus) -> Self {
        use archive::ExecutionStatus::*;
        match status {
            Prepared | Submitted | Unknown => Self::Unresolved,
            Succeeded => Self::Succeeded,
            Failed => Self::Failed,
        }
    }
}

pub(super) fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}
