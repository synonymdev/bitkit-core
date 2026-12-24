use thiserror::Error;

/// Errors of [`OnchainWallet`](super::OnchainWallet).
///
/// No variant carries a mnemonic, passphrase, seed, private key, address or balance. Some
/// carry the txid of a transaction of this wallet, which the app needs to act on them.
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
    #[error("The address is not a valid bitcoin address")]
    InvalidAddress,
    #[error("The address belongs to another network")]
    AddressNetworkMismatch,
    #[error("The amount is zero")]
    ZeroAmount,
    /// The network does not relay an output this small to this address.
    #[error("The amount is below the dust limit of {min_sats} sats")]
    AmountBelowDust { min_sats: u64 },
    #[error("The fee rate is below the minimum of {min_sat_per_kwu} sat/kwu")]
    FeeRateTooLow { min_sat_per_kwu: u64 },
    /// A guard against a fee typed in the wrong unit. Also returned when the transactions
    /// a new one would replace ask for a rate above the maximum.
    #[error("The fee rate is above the maximum of {max_sat_per_kwu} sat/kwu")]
    FeeRateTooHigh { max_sat_per_kwu: u64 },
    /// The spendable coins do not cover the amount and its fee. Also returned when only
    /// unconfirmed coins would cover it and the payment has to spend a coin that a lost
    /// transaction of this wallet spends: a node does not let a replacement add an
    /// unconfirmed coin.
    #[error("Insufficient funds for the amount and its fee")]
    InsufficientFunds,
    /// A chosen output is unknown, spent, immature, unconfirmed and not trusted, or held by
    /// another send that was prepared and not yet broadcast or cancelled.
    #[error("A chosen output cannot be spent now")]
    UtxoNotSpendable,
    #[error("The wallet has no spendable output for this")]
    NoSpendableOutputs,
    #[error("The transaction is not a pending or confirmed transaction of this wallet")]
    TransactionNotFound,
    #[error("The transaction is already confirmed")]
    TransactionAlreadyConfirmed,
    /// Some input of the transaction is not this wallet's, so it cannot sign a replacement.
    #[error("The transaction was not sent by this wallet")]
    TransactionNotOwned,
    /// The transaction does not signal replace-by-fee.
    #[error("The transaction cannot be replaced")]
    TransactionNotReplaceable,
    /// This very transaction was handed to a server before and is still listed by
    /// `list_pending_broadcasts`. Send it again with `rebroadcast_transaction`, or replace
    /// it with `bump_fee_by_rbf`.
    #[error("The transaction was broadcast before")]
    TransactionAlreadyBroadcast { txid: String },
    /// The send pays an address that the broadcast `txid` also pays, which no server has
    /// any more, and cannot spend a coin of every transaction of that payment. One of them
    /// and the new send could then both confirm and pay the recipient twice. Answer the
    /// dropped broadcast first: send it again with `rebroadcast_transaction`, replace it
    /// with `bump_fee_by_rbf`, or give it up with `dismiss_dropped_broadcast`, after which
    /// sends to the address are free again. `txid` is an entry of
    /// `list_pending_broadcasts` when the payment has one there.
    #[error("A dropped broadcast pays the same address")]
    DroppedBroadcastPaysAddress { txid: String },
    /// The send pays an address that the broadcast `txid` also pays, and no server has
    /// said yet whether it has that one: its answer is still awaited, or was lost. Until it
    /// is settled, a second payment could confirm beside it. Sync, which settles it, and
    /// send again; or raise its fee with `bump_fee_by_rbf`, which is the same payment.
    #[error("A broadcast with no settled outcome pays the same address")]
    UnsettledBroadcastPaysAddress { txid: String },
    /// The transaction has no stored broadcast of this wallet and pays a script-hash
    /// output, so it may fund a Lightning channel, whose transaction id must not change.
    /// It is not replaced. `accelerate_by_cpfp` raises its fee without changing it.
    #[error("The transaction may fund a channel and is not replaced")]
    TransactionMayFundChannel,
    /// The coins that would pay the send are unconfirmed, at the end of a chain of
    /// unconfirmed transactions as long as nodes relay. Wait for a confirmation, or name
    /// confirmed outputs. An amount those coins would not pay either is `InsufficientFunds`.
    #[error("Too many unconfirmed transactions come before the coins")]
    TooManyUnconfirmedAncestors,
    /// The transaction spends an output of `parent_txid`, which a sync dropped. Sending
    /// the child alone would be refused. Send the parent again first.
    #[error("The transaction spends an output of a dropped transaction")]
    ParentTransactionDropped { parent_txid: String },
    /// A pending transaction of this wallet spends an output of the one to replace and
    /// would be cancelled with it. `descendant_txid` is the last transaction of that chain:
    /// raise its fee instead, by replacing it or with a child, and miners take the chain.
    #[error("Another pending transaction of this wallet spends the transaction's outputs")]
    TransactionHasDescendant { descendant_txid: String },
    /// The wallet does not know every input of the transaction, so it cannot tell what fee
    /// it pays. Give a fee rate for the child instead of asking for one.
    #[error("The transaction's fee is not known to this wallet")]
    TransactionFeeUnknown,
    /// No coin of a send of everything or of a child holds more than its own fee at the
    /// rate asked for, or what the ones that do would deliver is below the dust limit, or
    /// no child can bring its parents to the rate asked for. A lower fee rate may make
    /// the coins worth sending.
    #[error("The coins are worth less than the fee of sending them")]
    UneconomicalOutputs,
    /// The transaction would spend a coin that a transaction this wallet handed out
    /// earlier spends too, and a node that kept that one takes the new one only at a
    /// higher rate than the one asked for. `min_sat_per_kwu` is a rate at which the call
    /// makes its transaction: what a node could ask or more, not always the lowest such
    /// rate, and in a wallet with many such transactions one at which the call names a
    /// higher rate again. From every call that builds or quotes a transaction, not only
    /// from a fee bump. The wallet never pays more than the rate it is asked for: ask
    /// again with this rate.
    #[error("The replacement needs a fee rate of at least {min_sat_per_kwu} sat/kwu")]
    ReplacementFeeTooLow { min_sat_per_kwu: u64 },
    /// The transaction has no change output to take the higher fee from and the wallet has
    /// no other confirmed coin worth adding at that rate. Child-pays-for-parent is the
    /// other way to speed it up.
    #[error("The transaction has no change output to pay a higher fee from")]
    NoChangeOutput,
    /// The transaction would spend more coins than one transaction may. Send less, or choose
    /// the outputs to spend.
    #[error("The transaction would be too large to relay")]
    TransactionTooLarge,
    /// The signed transaction is not what was asked for. It was not broadcast.
    #[error("The built transaction failed its final check: {reason}")]
    TransactionVerificationFailed { reason: String },
    #[error("The transaction could not be signed")]
    SigningFailed,
    #[error("The prepared send was cancelled")]
    PreparedSendCancelled,
    /// A prepared send holds its coins for a limited time. Prepare it again.
    #[error("The prepared send expired")]
    PreparedSendExpired,
    #[error("The prepared send was already broadcast")]
    PreparedSendAlreadyBroadcast,
    /// The server has no estimate for the confirmation target.
    #[error("The server has no fee estimate for this target")]
    FeeEstimateUnavailable,
    /// An input of the transaction was spent by another transaction since it was built.
    #[error("An input of the transaction is already spent")]
    InputsAlreadySpent,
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

    pub(super) fn verification(reason: &'static str) -> Self {
        Self::TransactionVerificationFailed {
            reason: reason.into(),
        }
    }

    pub(super) fn corrupt(reason: impl std::fmt::Display) -> Self {
        Self::StoreCorrupt {
            reason: reason.to_string(),
        }
    }
}
