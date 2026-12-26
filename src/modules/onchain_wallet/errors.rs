use thiserror::Error;

/// Errors of [`OnchainWallet`](super::OnchainWallet).
///
/// No variant carries a mnemonic, passphrase, seed, private key, address, txid or balance.
/// `reason` texts are written here or come from the operating system and SQLite; a server's
/// own message never goes into one.
#[derive(uniffi::Error, Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnchainWalletError {
    #[error("Invalid mnemonic")]
    InvalidMnemonic,
    #[error("Invalid input: {reason}")]
    InvalidInput { reason: String },
    #[error("Invalid Electrum server URL")]
    InvalidServerUrl,
    #[error("The account xpub does not match this wallet's seed")]
    AccountXpubMismatch,
    #[error("The stored wallet belongs to another seed or passphrase")]
    SeedMismatch,
    #[error("The stored wallet belongs to another network")]
    NetworkMismatch,
    /// The store cannot be read as a wallet. Recover with `onchain_wallet_delete_store`,
    /// a new wallet and `full_scan`.
    #[error("The wallet store is corrupt: {reason}")]
    StoreCorrupt { reason: String },
    /// The store was written by a newer version of this library.
    #[error("The wallet store has unsupported schema version {found}")]
    StoreUnsupportedVersion { found: u32 },
    /// Another open wallet uses the store.
    #[error("The wallet store is in use")]
    StoreInUse,
    /// A read or write of the store failed. Nothing was lost: a staged change is written again
    /// with the next one.
    #[error("Wallet store error: {reason}")]
    Persistence { reason: String },
    #[error("The wallet is stopped")]
    WalletStopped,
    #[error("The on-chain wallet account is not registered")]
    AccountNotRegistered,
    #[error("The address type is already monitored")]
    AddressTypeAlreadyMonitored,
    #[error("The address type is the primary one")]
    AddressTypeIsPrimary,
    #[error("The address type is not monitored")]
    AddressTypeNotMonitored,
    #[error("Invalid derivation index or count")]
    InvalidIndex,
    /// One call may reveal up to `max_index` now. Reveal to it and call again to go further.
    #[error("Cannot reveal past index {max_index} in one call")]
    RevealLimitExceeded { max_index: u32 },
    #[error("Could not connect to the Electrum server: {reason}")]
    Connection { reason: String },
    #[error("The Electrum server did not answer in time")]
    Timeout,
    /// The server answers for another chain than the wallet's network.
    #[error("The Electrum server is on another network")]
    ServerNetworkMismatch,
    #[error("Wallet sync failed: {reason}")]
    SyncFailed { reason: String },
    /// The server or the wallet changed while the sync ran. Nothing of it was applied to the
    /// accounts that changed; sync again.
    #[error("The sync was superseded by a server or account change")]
    SyncSuperseded,
    #[error("Internal error: {reason}")]
    Internal { reason: String },
}

impl OnchainWalletError {
    pub(super) fn internal(reason: impl Into<String>) -> Self {
        Self::Internal {
            reason: reason.into(),
        }
    }

    pub(super) fn invalid_input(reason: impl Into<String>) -> Self {
        Self::InvalidInput {
            reason: reason.into(),
        }
    }

    pub(super) fn persistence(reason: impl std::fmt::Display) -> Self {
        Self::Persistence {
            reason: reason.to_string(),
        }
    }

    pub(super) fn corrupt(reason: impl std::fmt::Display) -> Self {
        Self::StoreCorrupt {
            reason: reason.to_string(),
        }
    }
}
