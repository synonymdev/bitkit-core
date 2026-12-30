//! Accounts that a sign-up of this process just created, whose first profile
//! can be written with fewer checks.
//!
//! A mark is only a hint: the first publish still lists pubky.app (v0), and the
//! listing decides.
//!
//! A mark is held in memory only, by the client the sign-up ran on, so a client
//! change drops it. The next profile publish takes it, and any other write
//! under a profile's folders removes it first.

use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard};

use pubky::PublicKey;

use crate::ffi_guard::lock_or_recover;

/// The folders whose files decide where and how a profile is written.
const PROFILE_FOLDERS: [&str; 2] = ["pub/pubky.app/", "pub/social/"];

#[derive(Default)]
pub(super) struct NewAccounts(Mutex<HashSet<String>>);

impl NewAccounts {
    /// Mark the account that a sign-up just created.
    pub(super) fn mark(&self, owner: &PublicKey) {
        self.owners().insert(owner.z32());
    }

    /// Remove `owner`'s mark and say whether there was one.
    pub(super) fn take(&self, owner: &PublicKey) -> bool {
        self.owners().remove(&owner.z32())
    }

    /// Remove `owner`'s mark before a write to `path`, when the path is under a
    /// profile's folders.
    pub(super) fn forget_before_write(&self, owner: &PublicKey, path: &str) {
        let path = path.trim_start_matches('/');
        if PROFILE_FOLDERS
            .iter()
            .any(|folder| path.starts_with(folder))
        {
            self.take(owner);
        }
    }

    fn owners(&self) -> MutexGuard<'_, HashSet<String>> {
        // The set holds whole keys only, so it stays valid after a panic.
        lock_or_recover(&self.0, "new Pubky accounts")
    }
}
