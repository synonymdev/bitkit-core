//! `OnchainWallet`: the on-chain wallet on `bdk_wallet`, stored locally. See the README.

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
    OnchainKeychainKind, OnchainSyncKind, OnchainSyncResult, OnchainWalletAccount,
    OnchainWalletAccountConfig, OnchainWalletBalance, OnchainWalletConfig, OnchainWalletStatus,
    OnchainWalletTransaction, OnchainWalletUtxo,
};
pub use wallet::{onchain_wallet_delete_store, OnchainWallet};

#[cfg(test)]
mod tests;
