use bdk_wallet::KeychainKind;
use serde::{Deserialize, Serialize};

use crate::modules::activity::{TxInput, TxOutput};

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
    pub(super) const ALL: [Self; 4] = [
        Self::Legacy,
        Self::NestedSegwit,
        Self::NativeSegwit,
        Self::Taproot,
    ];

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
    /// Confirmed outputs and unconfirmed ones of transactions only this wallet could have
    /// made. A send spends exactly the outputs counted here.
    pub spendable_sats: u64,
}

#[derive(uniffi::Record, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OnchainWalletBalance {
    pub total_sats: u64,
    pub spendable_sats: u64,
    pub confirmed_sats: u64,
    /// Unconfirmed outputs of transactions only this wallet could have made: every input
    /// is the wallet's, back to confirmed coins. Change of a payment is the usual case.
    pub trusted_pending_sats: u64,
    /// Every other unconfirmed output, whichever address it pays to: its sender can still
    /// replace it. The output of a child that speeds up an incoming payment counts here
    /// too, since it falls with that payment.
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
    /// Received minus sent, over the accounts the app has: an account that is only kept
    /// loaded for a stored broadcast is left out. Negative for a payment, fee included.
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

/// A fee rate in satoshis per 1000 weight units. 1 sat/vB is 250.
#[derive(
    uniffi::Record, Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
pub struct OnchainFeeRate {
    pub sat_per_kwu: u64,
}

/// One output of a transaction.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq, Hash)]
pub struct OnchainOutPoint {
    pub txid: String,
    pub vout: u32,
}

/// How coins are chosen. Named after ldk-node's `CoinSelectionAlgorithm`.
#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnchainCoinSelectionAlgorithm {
    /// Looks for a set that needs no change, and falls back to a random draw.
    BranchAndBound,
    LargestFirst,
    OldestFirst,
    SingleRandomDraw,
}

/// Why a server refused a transaction. The server's own words are not passed on.
#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnchainBroadcastRejection {
    /// Below the server's minimum fee, or too little to replace the transaction it conflicts
    /// with.
    FeeTooLow,
    /// It spends a coin that a transaction in the mempool spends, and may not replace it.
    Conflict,
    /// A coin it spends does not exist or is already spent in a block.
    MissingInputs,
    /// Too many unconfirmed transactions in a row. Wait for a confirmation.
    TooLongMempoolChain,
    /// Valid, but against the server's relay rules.
    Policy,
    /// Not a valid transaction.
    Invalid,
}

/// What a broadcast came to. Named after ldk-node's `OnchainSendResult`.
#[derive(uniffi::Enum, Debug, Clone, PartialEq, Eq)]
pub enum OnchainSendResult {
    /// The server took the transaction, or already had it. `fee_sats` is the fee it pays.
    Accepted { txid: String, fee_sats: u64 },
    /// The server refused it. It is in no mempool through this wallet, its coins are
    /// spendable again, and it is no longer listed. Never returned for a send whose fee
    /// bump went out meanwhile: that one is `Unknown`.
    Rejected {
        txid: String,
        reason: OnchainBroadcastRejection,
    },
    /// The connection failed after the transaction was handed to it, or the answer made no
    /// sense, so the transaction may or may not be in the network. It stays listed and its
    /// coins stay spent. A later sync settles it; `rebroadcast_transaction` sends the same
    /// transaction again. Do not send the payment again while it is listed: a send to the
    /// same address fails with `UnsettledBroadcastPaysAddress` until a sync settled it.
    ///
    /// Also the result of a send that `bump_fee_by_rbf` replaced while its own answer was
    /// awaited, whatever the server said to it. The replacement then carries the payment
    /// and spends the coins; it is the entry of `list_pending_broadcasts` whose
    /// `replaces_txid` is this `txid`.
    Unknown { txid: String, fee_sats: u64 },
}

/// What `rebroadcast_transaction` came to. Unlike a first broadcast, none of these changes
/// what the wallet holds true about the transaction's coins: an earlier copy may have
/// arrived, so only a sync settles it.
#[derive(uniffi::Enum, Debug, Clone, PartialEq, Eq)]
pub enum OnchainRebroadcastResult {
    /// The server took the transaction, or already had it.
    Accepted { txid: String },
    /// The server refused this copy. That does not say the transaction is not in the
    /// network: `MissingInputs` is also the answer for one that confirmed and was spent.
    /// The transaction stays as it was before the call, pending with its coins spent.
    Refused {
        txid: String,
        reason: OnchainBroadcastRejection,
    },
    /// No usable answer.
    Unknown { txid: String },
}

/// What a send of everything comes to. Nothing is held for it.
#[derive(uniffi::Record, Debug, Clone, Copy, PartialEq, Eq)]
pub struct OnchainSendAllQuote {
    pub fee_sats: u64,
    /// What arrives at the address.
    pub recipient_amount_sats: u64,
    /// Coins that stay in the wallet: each costs more in fee at the quoted rate than it
    /// holds, so sending it would lower what arrives.
    pub left_out_inputs: u32,
    /// The value of those coins. It stays in the balance.
    pub left_out_sats: u64,
}

#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnchainBroadcastState {
    /// Handed to a server whose answer never came.
    Unknown,
    /// A server took it. It is not confirmed yet.
    Accepted,
    /// A sync found that the server does not have it, in its history or by its id, so the
    /// wallet stopped counting it: it is not in `list_transactions` and its coins are
    /// spendable again. The signed transaction is kept, because another node may still
    /// have it. To retry the payment call `rebroadcast_transaction` or `bump_fee_by_rbf`
    /// with its txid, which cannot pay twice; a new send to the same address is made to
    /// spend one of its coins, or fails. The entry ends when a sync sees the transaction
    /// again (`Accepted`), when a fee bump of it or such a new send is accepted, when it or
    /// a transaction spending one of its coins confirms, or with
    /// `dismiss_dropped_broadcast`.
    Dropped,
}

#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnchainBroadcastKind {
    Send,
    SendAll,
    /// A replacement that pays a higher fee.
    FeeBump,
    /// A child that pays for its parent.
    Cpfp,
}

/// A transaction this wallet broadcast that is not confirmed yet, or that a server lost
/// (`Dropped`).
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct OnchainPendingBroadcast {
    pub txid: String,
    pub state: OnchainBroadcastState,
    pub kind: OnchainBroadcastKind,
    pub fee_sats: u64,
    /// The transaction a fee bump replaces.
    pub replaces_txid: Option<String>,
    /// Unix seconds.
    pub created_at: u64,
    /// When it was last handed to a server, in Unix seconds.
    pub last_attempt_at: u64,
    pub attempts: u32,
}

/// A server's fee estimate for confirmation within `target_blocks`.
#[derive(uniffi::Record, Debug, Clone, Copy, PartialEq, Eq)]
pub struct OnchainFeeEstimate {
    pub target_blocks: u32,
    /// `None` when the server has no estimate for the target.
    pub fee_rate: Option<OnchainFeeRate>,
}

/// A transaction as an event carries it: what an activity needs, taken when the event was
/// made, so that handling the event later does not depend on what the wallet holds then.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnchainEventTransaction {
    /// Received minus sent, over the accounts the app has. Negative for a payment, fee
    /// included.
    pub amount_sats: i64,
    /// Known when the wallet knows every input's previous output.
    pub fee_sats: Option<u64>,
    pub fee_rate: Option<OnchainFeeRate>,
    /// For an incoming payment the wallet's address it pays, for an outgoing one the first
    /// address that is not the wallet's.
    pub address: Option<String>,
    /// When the wallet first saw the transaction unconfirmed, or else when the event was
    /// made, in seconds.
    pub first_seen: u64,
    pub inputs: Vec<TxInput>,
    pub outputs: Vec<TxOutput>,
}

#[derive(uniffi::Enum, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OnchainWalletEventKind {
    /// The transaction is in the wallet's list, unconfirmed: a new one, or one that was
    /// evicted and is back.
    Received {
        transaction: OnchainEventTransaction,
    },
    /// The transaction is in a block: for the first time, or in another block than before.
    Confirmed {
        transaction: OnchainEventTransaction,
        block_hash: String,
        block_height: u32,
        /// The block's time, in seconds.
        block_time: u64,
    },
    /// The transaction left the list, and `conflicts` are the listed transactions that spend
    /// one of its inputs.
    ///
    /// Also told for the transaction a new fee bump of this wallet replaces when that one
    /// had left the list before, as a dropped one whose `Evicted` was told: `conflicts` is
    /// the bump.
    Replaced { conflicts: Vec<String> },
    /// The transaction was confirmed and is unconfirmed again.
    Reorged,
    /// The transaction left the list and nothing listed spends its inputs.
    Evicted,
}

/// A change to the wallet's list of transactions, kept in the store until
/// `acknowledge_events` names its id.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnchainWalletEvent {
    /// Rises with every event of a store and is never used twice.
    #[serde(skip)]
    pub id: u64,
    pub txid: String,
    /// The app's own doing, which it need not announce: a transaction this wallet made,
    /// also when a sync finds it again after it was dropped, a transaction replaced only
    /// by ones this wallet made, or a dropped one the app dismissed.
    pub own: bool,
    /// Found by a full scan, so it can be old: the app builds its activity from it and
    /// does not announce it.
    pub history: bool,
    pub kind: OnchainWalletEventKind,
}
