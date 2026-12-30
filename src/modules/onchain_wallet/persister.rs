use std::sync::Arc;

use bdk_wallet::{ChangeSet, WalletPersister};

use super::errors::OnchainWalletError;
use super::store::{AccountWrite, SideWrite, Store};

/// Appends after which the account's rows are rewritten as one.
const COMPACT_EVERY_APPENDS: usize = 128;

/// Loads one account's change sets from the store and creates the account in it.
///
/// It does not write the changes of a loaded account: those go out through the wallet's one
/// write, with the changes of every other account and the broadcast rows that belong to
/// them, so that no part reaches the disk without the rest. The persister holds what that
/// write needs to know about the account.
pub(super) struct AccountPersister {
    store: Arc<Store>,
    account_id: i64,
    /// Writes that commit with the account's next change set.
    side_writes: Vec<SideWrite>,
    appends: usize,
    /// True until the account's first change set, its descriptors, is stored.
    creating: bool,
}

impl AccountPersister {
    pub(super) fn new(store: Arc<Store>, account_id: i64) -> Self {
        Self {
            store,
            account_id,
            side_writes: Vec::new(),
            appends: 0,
            creating: false,
        }
    }

    pub(super) fn account_id(&self) -> i64 {
        self.account_id
    }

    /// Queues a write for the transaction of the next change set.
    pub(super) fn queue(&mut self, side_write: SideWrite) {
        self.side_writes.push(side_write);
    }

    /// The side writes waiting for the next write.
    pub(super) fn queued(&self) -> &[SideWrite] {
        &self.side_writes
    }

    /// Tells the persister that the wallet's write stored the account's change set, when
    /// `changeset`, and its first `side_writes` queued writes. Returns whether the
    /// account's rows are due to be rewritten as one.
    pub(super) fn stored(&mut self, changeset: bool, side_writes: usize) -> bool {
        self.side_writes
            .drain(..side_writes.min(self.side_writes.len()));
        if !changeset {
            return false;
        }
        self.appends += 1;
        self.appends.is_multiple_of(COMPACT_EVERY_APPENDS)
    }
}

impl WalletPersister for AccountPersister {
    type Error = OnchainWalletError;

    fn initialize(persister: &mut Self) -> Result<ChangeSet, Self::Error> {
        let changeset = persister.store.load_changeset(persister.account_id)?;
        persister.creating = changeset.descriptor.is_none();
        Ok(changeset)
    }

    fn persist(persister: &mut Self, changeset: &ChangeSet) -> Result<(), Self::Error> {
        // BDK calls this when it creates a wallet. Nothing else may: a change set written
        // here would reach the disk without the rows that belong to it.
        if !persister.creating {
            return Err(OnchainWalletError::internal(
                "an account's changes are written by the wallet, not by its persister",
            ));
        }
        persister.store.write_batch(
            &[AccountWrite {
                account_id: persister.account_id,
                changeset: Some(changeset.clone()),
                side_writes: Vec::new(),
            }],
            &[],
            &[],
        )?;
        persister.creating = false;
        Ok(())
    }
}
