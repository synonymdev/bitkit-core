//! The answer of a homeserver record look made ahead of a sign-up, so that the
//! sign-up has less to wait for.
//!
//! Only a yes, the identity names no homeserver, is kept: for one identity, in
//! memory, by the client the look ran on, for one sign-up, and for less than
//! [`MAX_AGE`].

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use pubky::PublicKey;
use tokio::sync::watch;

use crate::ffi_guard::lock_or_recover;

/// How old an answer may be when a sign-up uses it.
const MAX_AGE: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct PreparedSignUp {
    kept: Mutex<Kept>,
}

#[derive(Default)]
struct Kept {
    /// Numbers the looks. Only the latest may keep its answer, and leaving or
    /// a sign-up of another identity moves past it.
    latest: u64,
    /// The latest look, while it runs and is wanted.
    running: Option<Look>,
    absent: Option<Absent>,
}

struct Look {
    owner: String,
    /// Nothing is sent: dropping it ends the waits for this look.
    ended: watch::Sender<()>,
}

/// An identity that names no homeserver.
struct Absent {
    owner: String,
    /// When its look answered, on two clocks: the monotonic one stands still
    /// while the device sleeps, and the wall clock can be set back.
    at: Instant,
    wall: SystemTime,
}

impl Absent {
    fn is_fresh(&self) -> bool {
        self.is_fresh_at(Instant::now(), SystemTime::now())
    }

    /// Whether both clocks say it came less than [`MAX_AGE`] before `now`.
    fn is_fresh_at(&self, now: Instant, wall_now: SystemTime) -> bool {
        now.saturating_duration_since(self.at) < MAX_AGE
            && wall_now
                .duration_since(self.wall)
                .is_ok_and(|age| age < MAX_AGE)
    }
}

/// A look that runs. Its end, however it comes, ends the waits for it.
struct Running {
    prepared: Arc<PreparedSignUp>,
    number: u64,
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut kept = self.prepared.kept();
        if kept.latest == self.number {
            kept.running = None;
        }
    }
}

impl PreparedSignUp {
    /// Run `look`, which says whether `owner` names no homeserver, keep a yes
    /// in place of any earlier answer and return what it said.
    ///
    /// The look counts as running from this call on, before anything polls it,
    /// so that whatever ends it after the call does.
    pub(super) fn look<E>(
        self: &Arc<Self>,
        owner: &PublicKey,
        look: impl Future<Output = Result<bool, E>>,
    ) -> impl Future<Output = Result<bool, E>> {
        let running = self.begin(owner);
        let owner = owner.z32();
        async move {
            let absent = look.await?;
            let mut kept = running.prepared.kept();
            if absent && kept.latest == running.number {
                kept.absent = Some(Absent {
                    owner,
                    at: Instant::now(),
                    wall: SystemTime::now(),
                });
            }
            // Freed before `running` drops, which takes it again.
            drop(kept);
            drop(running);
            Ok(absent)
        }
    }

    fn begin(self: &Arc<Self>, owner: &PublicKey) -> Running {
        let mut kept = self.kept();
        kept.latest += 1;
        kept.absent = None;
        kept.running = Some(Look {
            owner: owner.z32(),
            ended: watch::channel(()).0,
        });
        Running {
            prepared: self.clone(),
            number: kept.latest,
        }
    }

    /// Whether a fresh look found no homeserver of `owner`. Waits for a running
    /// look of `owner`, at most that one, and forgets the answer, whoever it
    /// was about.
    ///
    /// Only an answer there is, or a look that runs, at this call counts. One
    /// made for a later sign-up is left to that, however late this is polled.
    pub(super) fn take(self: &Arc<Self>, owner: &PublicKey) -> impl Future<Output = bool> {
        let prepared = self.clone();
        let (found, running) = self.claim(&owner.z32());
        async move {
            let Some((number, mut ended)) = running else {
                return found;
            };
            let _ = ended.changed().await;
            let mut kept = prepared.kept();
            kept.latest == number && kept.absent.take().is_some_and(|absent| absent.is_fresh())
        }
    }

    /// Take the answer, and whether it is a fresh one about `owner`, or the
    /// number and the end of a running look of `owner`. Ends any other look.
    fn claim(&self, owner: &str) -> (bool, Option<(u64, watch::Receiver<()>)>) {
        let mut kept = self.kept();
        if let Some(look) = &kept.running {
            if look.owner == owner {
                return (false, Some((kept.latest, look.ended.subscribe())));
            }
            kept.latest += 1;
            kept.running = None;
        }
        let absent = kept.absent.take();
        let found = absent.is_some_and(|absent| absent.owner == owner && absent.is_fresh());
        (found, None)
    }

    /// Forget the answer and that of a running look, and end the waits for it.
    pub(super) fn discard(&self) {
        let mut kept = self.kept();
        kept.latest += 1;
        kept.running = None;
        kept.absent = None;
    }

    /// Change when the kept answer came, on either clock.
    #[cfg(test)]
    pub(super) fn change_answer_times(&self, change: impl FnOnce(&mut Instant, &mut SystemTime)) {
        if let Some(absent) = self.kept().absent.as_mut() {
            change(&mut absent.at, &mut absent.wall);
        }
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        // No change can leave a half-made answer that counts, so it stays
        // valid after a panic.
        lock_or_recover(&self.kept, "prepared Pubky sign-up")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On fixed clocks, so a slow run can't make the last fresh second old.
    #[test]
    fn an_answer_is_fresh_up_to_the_last_second_of_the_minute() {
        let (at, wall) = (Instant::now(), SystemTime::now());
        let answer = Absent {
            owner: String::new(),
            at,
            wall,
        };
        for (age, wall_age, fresh) in [(59, 59, true), (60, 59, false), (59, 60, false)] {
            let now = at + Duration::from_secs(age);
            let wall_now = wall + Duration::from_secs(wall_age);
            assert_eq!(
                answer.is_fresh_at(now, wall_now),
                fresh,
                "{age} s and {wall_age} s"
            );
        }
    }
}
