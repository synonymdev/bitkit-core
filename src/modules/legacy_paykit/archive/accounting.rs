use serde::Deserialize;

use super::{Amount, Discard, Timestamp};

#[derive(Deserialize)]
pub struct Accounting<'a> {
    _revision: u64,
    _epoch: &'a str,
    _requires_reconciliation: bool,
    _associations: Discard<Association<'a>>,
    pub occurrences: Vec<Occurrence<'a>>,
    _watermarks: Discard<(&'a str, &'a str, &'a str, Timestamp)>,
}

#[derive(Deserialize)]
struct Association<'a> {
    #[serde(borrow)]
    _request: Scope<'a>,
    _revisions: Discard<Revision<'a>>,
}

#[derive(Deserialize)]
struct Revision<'a> {
    _revision: u64,
    _allowance: &'a str,
    _effective: Option<Timestamp>,
    _authorization: Option<&'a str>,
    _authorized: Timestamp,
}

#[derive(Deserialize)]
pub struct Scope<'a> {
    pub owner: &'a str,
    pub counterparty: &'a str,
    pub request_id: &'a str,
}

#[derive(Deserialize)]
pub struct Occurrence<'a> {
    #[serde(borrow)]
    pub scope: Scope<'a>,
    pub billing_period: Option<(Timestamp, Timestamp)>,
    _disposition: Disposition<'a>,
    _allowance: Option<&'a str>,
    _association_revision: Option<u64>,
    pub attempts: Vec<Attempt<'a>>,
}

#[derive(Deserialize)]
enum Disposition<'a> {
    Automatic,
    Deferred { _reason: &'a str },
    ManualOnly,
}

#[derive(Deserialize)]
pub struct Attempt<'a> {
    pub attempt_id: &'a str,
    // The index of the mode, so one that isn't known doesn't fail the import.
    mode: u32,
    _allowance: Option<&'a str>,
    _association_revision: Option<u64>,
    pub amount: Amount<'a>,
    pub admitted_at: Timestamp,
    pub status: ExecutionStatus,
    _epoch: &'a str,
}

impl Attempt<'_> {
    /// Whether an Allowance started it. The only other mode is manual.
    pub fn is_automatic(&self) -> bool {
        self.mode == 0
    }
}

#[derive(Deserialize)]
pub enum ExecutionStatus {
    Prepared,
    Submitted,
    Unknown,
    Succeeded,
    Failed,
}
