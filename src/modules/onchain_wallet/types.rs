use bdk_wallet::KeychainKind;
use serde::{Deserialize, Serialize};

/// Highest BIP 44 account index.
pub const MAX_ONCHAIN_WALLET_ACCOUNT_INDEX: u32 = (1 << 31) - 1;

/// Script type of a wallet account. Named after ldk-node's `AddressType`.
#[derive(
    uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
pub enum OnchainAddressType {
    /// P2PKH, BIP 44.
    Legacy,
    /// P2SH-P2WPKH, BIP 49.
    NestedSegwit,
    /// P2WPKH, BIP 84.
    NativeSegwit,
    /// P2TR, BIP 86.
    Taproot,
}

impl OnchainAddressType {
    pub(super) fn bip_purpose(self) -> u32 {
        match self {
            OnchainAddressType::Legacy => 44,
            OnchainAddressType::NestedSegwit => 49,
            OnchainAddressType::NativeSegwit => 84,
            OnchainAddressType::Taproot => 86,
        }
    }

    /// The name kept in the store. Never change one: stored rows are found by it.
    pub(super) fn storage_name(self) -> &'static str {
        match self {
            OnchainAddressType::Legacy => "legacy",
            OnchainAddressType::NestedSegwit => "nested_segwit",
            OnchainAddressType::NativeSegwit => "native_segwit",
            OnchainAddressType::Taproot => "taproot",
        }
    }
}

#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OnchainKeychainKind {
    /// Receive addresses (`…/0/i`).
    External,
    /// Change addresses (`…/1/i`).
    Internal,
}

impl From<OnchainKeychainKind> for KeychainKind {
    fn from(keychain: OnchainKeychainKind) -> Self {
        match keychain {
            OnchainKeychainKind::External => KeychainKind::External,
            OnchainKeychainKind::Internal => KeychainKind::Internal,
        }
    }
}

impl From<KeychainKind> for OnchainKeychainKind {
    fn from(keychain: KeychainKind) -> Self {
        match keychain {
            KeychainKind::External => OnchainKeychainKind::External,
            KeychainKind::Internal => OnchainKeychainKind::Internal,
        }
    }
}

/// One BDK wallet of the aggregate: a script type at an account index
/// (`m/purpose'/coin_type'/account_index'`).
#[derive(uniffi::Record, Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OnchainWalletAccount {
    pub address_type: OnchainAddressType,
    pub account_index: u32,
}

impl OnchainWalletAccount {
    pub(super) const fn account_zero(address_type: OnchainAddressType) -> Self {
        Self {
            address_type,
            account_index: 0,
        }
    }
}

/// An account at index 1 or above, with the xpub the app holds for it. The xpub must be the
/// one this wallet's seed gives at `m/purpose'/coin_type'/account_index'`.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct OnchainWalletAccountConfig {
    pub address_type: OnchainAddressType,
    pub account_index: u32,
    pub xpub: String,
}

/// The accounts a wallet loads, and how it counts its balance.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct OnchainWalletConfig {
    /// Script type of account 0 that new addresses and change come from.
    pub address_type: OnchainAddressType,
    /// Other script types of account 0 to watch and spend from.
    pub address_types_to_monitor: Vec<OnchainAddressType>,
    /// Accounts at index 1 and above.
    pub onchain_wallet_accounts: Vec<OnchainWalletAccountConfig>,
    /// Counts unconfirmed outputs received from others as spendable. The sender can still
    /// replace such a payment.
    pub include_untrusted_pending_in_spendable: bool,
}

#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct OnchainAddressInfo {
    pub index: u32,
    pub address: String,
    pub keychain: OnchainKeychainKind,
}

/// Balance of one account, or of all of them.
#[derive(uniffi::Record, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OnchainAddressTypeBalance {
    /// Confirmed, pending and immature outputs.
    pub total_sats: u64,
    /// Confirmed outputs and the wallet's own unconfirmed change.
    pub spendable_sats: u64,
}

#[derive(uniffi::Record, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OnchainWalletBalance {
    pub total_sats: u64,
    pub spendable_sats: u64,
    pub confirmed_sats: u64,
    /// Unconfirmed outputs of transactions the wallet made itself.
    pub trusted_pending_sats: u64,
    /// Unconfirmed outputs received from others.
    pub untrusted_pending_sats: u64,
    /// Coinbase outputs that are not yet mature.
    pub immature_sats: u64,
}

#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct OnchainWalletUtxo {
    pub txid: String,
    pub vout: u32,
    pub value_sats: u64,
    pub address: Option<String>,
    pub account: OnchainWalletAccount,
    pub keychain: OnchainKeychainKind,
    pub derivation_index: u32,
    pub is_confirmed: bool,
    pub confirmation_height: Option<u32>,
}

#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct OnchainWalletTransaction {
    pub txid: String,
    /// Received minus sent, over all loaded accounts. Negative for a payment, fee included.
    pub amount_sats: i64,
    /// Known when the wallet knows every input's previous output.
    pub fee_sats: Option<u64>,
    pub is_confirmed: bool,
    pub confirmation_height: Option<u32>,
    pub confirmation_block_hash: Option<String>,
    /// Block time when confirmed, in seconds.
    pub confirmation_time: Option<u64>,
    /// When an unconfirmed transaction was first and last seen in the mempool, in seconds.
    pub first_seen: Option<u64>,
    pub last_seen: Option<u64>,
}

#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnchainSyncKind {
    /// Asks the server about the scripts the wallet already knows.
    Incremental,
    /// Walks each keychain until `stop_gap` unused scripts in a row.
    FullScan,
}

#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct OnchainAccountSyncResult {
    pub account: OnchainWalletAccount,
    pub kind: OnchainSyncKind,
}

#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct OnchainSyncResult {
    /// Accounts whose update was applied and stored.
    pub synced_accounts: Vec<OnchainAccountSyncResult>,
    /// Height of the wallet's chain tip after the sync.
    pub tip_height: u32,
    /// True when this call waited for a sync already running and returns its result.
    pub joined: bool,
}

/// What the wallet knows about its last syncs, read from the store.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct OnchainWalletStatus {
    pub tip_height: u32,
    pub tip_hash: String,
    /// Unix seconds of the oldest last successful sync among the loaded accounts; `None` until
    /// every loaded account has synced once.
    pub latest_sync_timestamp: Option<u64>,
    pub electrum_url: String,
}
