use std::sync::Arc;

use bdk_wallet::{ChangeSet, WalletPersister};

use super::errors::OnchainWalletError;
use super::store::{SideWrite, Store};

/// Appends after which the account's rows are rewritten as one.
const COMPACT_EVERY_APPENDS: usize = 128;

/// Writes one account's change sets to the store.
pub(super) struct AccountPersister {
    store: Arc<Store>,
    account_id: i64,
    /// Writes that commit with the next change set, or on [`Self::flush`].
    side_writes: Vec<SideWrite>,
    appends: usize,
    /// The aggregate wallet reports a failed write without its cause; this keeps it.
    last_error: Option<OnchainWalletError>,
}

impl AccountPersister {
    pub(super) fn new(store: Arc<Store>, account_id: i64) -> Self {
        Self {
            store,
            account_id,
            side_writes: Vec::new(),
            appends: 0,
            last_error: None,
        }
    }

    pub(super) fn account_id(&self) -> i64 {
        self.account_id
    }

    /// Queues a write for the transaction of the next change set.
    pub(super) fn queue(&mut self, side_write: SideWrite) {
        self.side_writes.push(side_write);
    }

    /// Writes queued side writes that no change set carried. On failure they stay queued.
    pub(super) fn flush(&mut self) -> Result<(), OnchainWalletError> {
        self.store
            .write_side_writes(self.account_id, &self.side_writes)?;
        self.side_writes.clear();
        Ok(())
    }

    /// The cause of the last failed write, once.
    pub(super) fn take_error(&mut self) -> Option<OnchainWalletError> {
        self.last_error.take()
    }
}

impl WalletPersister for AccountPersister {
    type Error = OnchainWalletError;

    fn initialize(persister: &mut Self) -> Result<ChangeSet, Self::Error> {
        persister.store.load_changeset(persister.account_id)
    }

    fn persist(persister: &mut Self, changeset: &ChangeSet) -> Result<(), Self::Error> {
        if let Err(error) =
            persister
                .store
                .append(persister.account_id, changeset, &persister.side_writes)
        {
            // BDK keeps the change set staged, and the side writes stay queued here, so the
            // next write carries both.
            persister.last_error = Some(error.clone());
            return Err(error);
        }
        persister.side_writes.clear();
        persister.last_error = None;
        persister.appends += 1;
        if persister.appends.is_multiple_of(COMPACT_EVERY_APPENDS) {
            if let Err(error) = persister.store.compact(persister.account_id) {
                log::warn!("onchain wallet: change sets were not compacted: {error}");
            }
        }
        Ok(())
    }
}
