//! The answer of a homeserver record look made ahead of a sign-up, so that the
//! sign-up has less to wait for.
//!
//! Only "no record" is kept: for one identity, in memory, by the client the
//! look ran on, for one sign-up, and for less than [`MAX_AGE`].

use std::future::Future;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use pubky::PublicKey;
use tokio::sync::Mutex as TokioMutex;

use crate::ffi_guard::lock_or_recover;

/// How old an answer may be when a sign-up uses it.
const MAX_AGE: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct PreparedSignUp {
    /// Held while a look runs, so that a sign-up waits for its answer.
    looking: TokioMutex<()>,
    kept: Mutex<Kept>,
}

#[derive(Default)]
struct Kept {
    /// Counts the discards, so that a look they overtook keeps nothing.
    discards: u64,
    /// The identity without a record, and when its look answered.
    absent: Option<(String, Instant)>,
}

impl PreparedSignUp {
    /// Run `look`, which says whether `owner` has no record, keep a yes in
    /// place of any earlier answer and return what it said.
    pub(super) async fn look<E>(
        &self,
        owner: &PublicKey,
        look: impl Future<Output = Result<bool, E>>,
    ) -> Result<bool, E> {
        let discards = self.kept().discards;
        let _looking = self.looking.lock().await;
        self.kept().absent = None;
        let absent = look.await?;
        if absent {
            let mut kept = self.kept();
            if kept.discards == discards {
                kept.absent = Some((owner.z32(), Instant::now()));
            }
        }
        Ok(absent)
    }

    /// Whether a fresh look found no record of `owner`. Waits for a running
    /// look, and forgets the answer, whoever it was about.
    pub(super) async fn take(&self, owner: &PublicKey) -> bool {
        let _looking = self.looking.lock().await;
        self.kept()
            .absent
            .take()
            .is_some_and(|(looked_at, answered)| {
                looked_at == owner.z32() && answered.elapsed() < MAX_AGE
            })
    }

    /// Forget the answer, that of a running look too.
    pub(super) fn discard(&self) {
        let mut kept = self.kept();
        kept.discards += 1;
        kept.absent = None;
    }

    /// Let the kept answer be `by` older.
    #[cfg(test)]
    pub(super) fn age(&self, by: Duration) {
        if let Some((_, answered)) = self.kept().absent.as_mut() {
            *answered = answered.checked_sub(by).expect("the clock reaches back");
        }
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        // Every change is one assignment, so it stays valid after a panic.
        lock_or_recover(&self.kept, "prepared Pubky sign-up")
    }
}
