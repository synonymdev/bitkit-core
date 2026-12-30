//! `OnchainWallet`: the on-chain wallet on `bdk_wallet`, stored locally. See the README.

mod batching;
mod descriptors;
mod electrum;
mod errors;
mod persister;
mod store;
mod types;
mod wallet;

pub use errors::OnchainWalletError;
pub use types::{
    OnchainAccountSyncResult, OnchainAddressInfo, OnchainAddressType, OnchainAddressTypeBalance,
    OnchainBroadcastKind, OnchainBroadcastRejection, OnchainBroadcastState,
    OnchainCoinSelectionAlgorithm, OnchainEventTransaction, OnchainFeeEstimate, OnchainFeeRate,
    OnchainKeychainKind, OnchainOutPoint, OnchainPendingBroadcast, OnchainRebroadcastResult,
    OnchainSendAllQuote, OnchainSendResult, OnchainSyncKind, OnchainSyncResult,
    OnchainWalletAccount, OnchainWalletAccountConfig, OnchainWalletBalance, OnchainWalletConfig,
    OnchainWalletEvent, OnchainWalletEventKind, OnchainWalletStatus, OnchainWalletTransaction,
    OnchainWalletUtxo,
};
pub use wallet::{onchain_wallet_delete_store, OnchainWallet, PreparedOnchainSend};

#[cfg(test)]
mod tests;
