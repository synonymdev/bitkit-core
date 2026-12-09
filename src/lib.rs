// This crate ships inside a wallet, so nothing here may write to the process
// stdio. `println!`/`eprintln!` bypass the `log` facade the platforms route to
// their own sinks, and anything printed can be captured by a debugger, a
// redirected stdio stream or a sysdiagnose bundle. Use `log::*` instead.
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]

uniffi::setup_scaffolding!();

// Initialize Android logger so Rust log::info! calls appear in logcat
#[cfg(target_os = "android")]
fn init_android_logger() {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        android_logger::init_once(
            android_logger::Config::default()
                .with_max_level(log::LevelFilter::Debug)
                .with_tag("BitkitRust"),
        );
        log::info!("[BitkitRust] Android logger initialized");
    });
}

mod modules;

use once_cell::sync::OnceCell;

// Re-export Trezor callback types and traits so UniFFI discovers them at the crate root
use crate::activity::{
    derive_wallet_id as derive_wallet_id_inner, Activity, ActivityDB, ActivityError,
    ActivityFilter, ActivityTags, ClosedChannelDetails, DbError, LightningActivity,
    OnchainActivity, PaymentType, PreActivityMetadata, SortDirection, TransactionDetails,
    DEFAULT_WALLET_ID,
};
use crate::modules::blocktank::{
    BlocktankDB, BlocktankError, BtOrderState2, CJitStateEnum, ChannelLiquidityOptions,
    ChannelLiquidityParams, CreateCjitOptions, CreateOrderOptions, DefaultLspBalanceParams,
    IBt0ConfMinTxFeeWindow, IBtBolt11Invoice, IBtEstimateFeeResponse, IBtEstimateFeeResponse2,
    IBtInfo, IBtOrder, ICJitEntry, IGift,
};
pub use crate::modules::hardware_wallet::{
    get_supported_hardware_wallets, HardwareWalletTransport, HardwareWalletVendor,
    SupportedHardwareWallet,
};
use crate::modules::jade::JadeManager;
pub use crate::modules::jade::{
    jade_set_transport_callback, JadeAccount, JadeAccountExport, JadeAddressVariant,
    JadeDeviceInfo, JadeError, JadeNativeDevice, JadeNetwork, JadePingStatus, JadeSignedMessage,
    JadeState, JadeTransportCallback, JadeTransportErrorCode, JadeTransportKind,
    JadeTransportReadResult, JadeTransportResult, JadeVersionInfo, JadeXpubResponse,
};
pub use crate::modules::pubky::{
    PubkyAuthCompanionClaim, PubkyAuthDetails, PubkyAuthKind, PubkyClientConfig,
    PubkyCompanionClaimError, PubkyError, PubkyGrantAuthRequest, PubkyGrantSession, PubkyProfile,
    PubkyProfileLink, PubkyProfileSnapshot, PubkyProfileUpdate,
};
use crate::modules::pubky_swaps::{
    self as pubky_swaps, PubkySwapError, PubkySwapRestoreReport, PubkySwapRoutePayment,
    PubkySwapRouteStatus, PubkySwapSentPayment, SwapRouteEdge,
};
use crate::modules::trezor::account_type_to_script_type;
pub use crate::modules::trezor::{
    get_transport_callback, trezor_is_ble_available, trezor_set_transport_callback,
    trezor_set_ui_callback, NativeDeviceInfo, PassphraseResponse, TrezorCallMessageResult,
    TrezorTransportCallback, TrezorTransportErrorCode, TrezorTransportReadResult,
    TrezorTransportWriteResult, TrezorUiCallback, WalletSelection,
};
use crate::modules::trezor::{
    TrezorAddressResponse, TrezorCoinType, TrezorDeviceInfo, TrezorError, TrezorFeatures,
    TrezorGetAddressParams, TrezorGetPublicKeyParams, TrezorManager, TrezorPublicKeyResponse,
    TrezorScriptType, TrezorSignMessageParams, TrezorSignTxParams, TrezorSignedMessageResponse,
    TrezorSignedTx, TrezorVerifyMessageParams,
};
pub use crate::modules::ur::{
    passport_parse_account_export, ur_encode_crypto_psbt, PassportAccount, PassportAccountExport,
    UrDecoder, UrDecoderStatus, UrError, UrPayload,
};
use crate::modules::wake::{
    WakeAckOutcome, WakeDevice, WakeDeviceSecret, WakeEnvelope, WakeEnvironment, WakeError,
    WakeGrant, WakeGrantSummary, WakeIdentityProof, WakeKeyPair, WakePlatform, WakeRegistration,
    WakeRegistrationRequest, WakeServerInfo, WakeSubscription, WakeTopic,
};
pub use crate::onchain::WordCount;
use crate::onchain::{
    broadcast_raw_tx, get_account_info, get_address_info, get_transaction_detail,
    get_transaction_history, AccountInfoError, AccountInfoResult, AccountType, AddressError,
    BroadcastError, GetAddressResponse, GetAddressesResponse, LegacyRnCloseRecoveryScanResult,
    LegacyRnCloseRecoverySweepPreview, Network, OnchainError, SingleAddressInfoResult, SweepError,
    SweepResult, SweepTransactionPreview, SweepableBalances, TransactionDetail,
    TransactionHistoryResult, ValidationResult, DEFAULT_GAP_LIMIT,
};
use crate::onchain::{compose_transaction, ComposeParams, ComposeResult};
use crate::onchain::{
    start_watcher, stop_all_watchers, stop_watcher, EventListener, WatcherParams,
};
pub use modules::activity;
pub use modules::lnurl;
pub use modules::onchain;
pub use modules::paykit_route::{
    PaykitAmount, PaykitBalance, PaykitEndpoint, PaykitEndpointFilter, PaykitEndpointSkip,
    PaykitRoute, PaykitRouteError, PaykitRouteRequest, ServiceRouteLeg, SkippedPaykitEndpoint,
};
pub use modules::scanner::{DecodingError, LnurlPayData, Scanner};
pub use modules::seedqr::{decode_compact_seed_qr, decode_standard_seed_qr, SeedQrError};
pub use modules::usdt::{
    usdt_address, usdt_format_amount, usdt_parse_amount, usdt_parse_payment_request,
    usdt_validate_recipient, UsdtBackup, UsdtBridgeProvider, UsdtDeposit, UsdtDepositAddress,
    UsdtDepositClient, UsdtDepositDetail, UsdtDepositNetwork, UsdtDepositOrder, UsdtDepositPage,
    UsdtDestination, UsdtError, UsdtOrchestraTransfer, UsdtPaymentProof, UsdtPaymentProofBinding,
    UsdtPaymentRequest, UsdtQuote, UsdtTransfer, UsdtTransferStatus, UsdtVerifiedPayment,
    UsdtWallet,
};

use bip39::Mnemonic;
use bitcoin::bip32::Xpriv;
use bitcoin::Network as BitcoinNetwork;
use std::str::FromStr;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::runtime::Runtime;
use tokio::sync::Mutex as TokioMutex;

pub struct DatabaseConnections {
    activity_db: Option<ActivityDB>,
}

pub struct AsyncDatabaseConnections {
    blocktank_db: Option<BlocktankDB>,
}
// Two separate global states for sync and async connections
static DB: OnceCell<StdMutex<DatabaseConnections>> = OnceCell::new();
static ASYNC_DB: OnceCell<TokioMutex<AsyncDatabaseConnections>> = OnceCell::new();
static RUNTIME: OnceCell<Runtime> = OnceCell::new();
static TREZOR_MANAGER: OnceCell<TrezorManager> = OnceCell::new();
static JADE_MANAGER: OnceCell<JadeManager> = OnceCell::new();

fn ensure_runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| Runtime::new().expect("Failed to create Tokio runtime"))
}

/// Helper function to get a reference to the activity database connections
fn get_activity_db() -> Result<std::sync::MutexGuard<'static, DatabaseConnections>, ActivityError> {
    let cell = DB.get().ok_or(ActivityError::ConnectionError {
        error_details: "Database not initialized. Call init_db first.".to_string(),
    })?;
    Ok(cell.lock().unwrap())
}

#[uniffi::export]
pub async fn decode(invoice: String) -> Result<Scanner, DecodingError> {
    let rt = ensure_runtime();
    rt.spawn(async move { Scanner::decode(invoice).await })
        .await
        .unwrap()
}

#[uniffi::export]
pub async fn get_lnurl_invoice(
    address: String,
    amount_satoshis: u64,
) -> Result<String, lnurl::LnurlError> {
    let rt = ensure_runtime();
    rt.spawn(async move { lnurl::get_lnurl_invoice(&address, amount_satoshis).await })
        .await
        .unwrap()
}

#[uniffi::export]
pub async fn get_lnurl_invoice_for_pay_data(
    data: LnurlPayData,
    amount_msats: u64,
    comment: Option<String>,
) -> Result<String, lnurl::LnurlError> {
    let rt = ensure_runtime();
    rt.spawn(
        async move { lnurl::get_lnurl_invoice_for_pay_data(data, amount_msats, comment).await },
    )
    .await
    .unwrap()
}

#[uniffi::export]
pub fn create_channel_request_url(
    k1: String,
    callback: String,
    local_node_id: String,
    is_private: bool,
    cancel: bool,
) -> Result<String, lnurl::LnurlError> {
    let params = lnurl::ChannelRequestParams {
        k1,
        callback,
        local_node_id,
        is_private,
        cancel,
    };
    lnurl::create_channel_request_url(params)
}

#[uniffi::export]
pub fn create_withdraw_callback_url(
    k1: String,
    callback: String,
    payment_request: String,
) -> Result<String, lnurl::LnurlError> {
    let params = lnurl::WithdrawCallbackParams {
        k1,
        callback,
        payment_request,
    };
    lnurl::create_withdraw_callback_url(params)
}

#[uniffi::export]
pub async fn lnurl_auth(
    domain: String,
    k1: String,
    callback: String,
    bip32_mnemonic: String,
    network: Option<Network>,
    bip39_passphrase: Option<String>,
) -> Result<String, lnurl::LnurlError> {
    let mnemonic =
        Mnemonic::parse(&bip32_mnemonic).map_err(|_| lnurl::LnurlError::AuthenticationFailed)?;

    let bitcoin_network = match network.unwrap_or(Network::Bitcoin) {
        Network::Bitcoin => BitcoinNetwork::Bitcoin,
        Network::Testnet => BitcoinNetwork::Testnet,
        Network::Testnet4 => BitcoinNetwork::Testnet,
        Network::Signet => BitcoinNetwork::Signet,
        Network::Regtest => BitcoinNetwork::Regtest,
    };

    let seed = mnemonic.to_seed(bip39_passphrase.as_deref().unwrap_or(""));
    let root = Xpriv::new_master(bitcoin_network, &seed)
        .map_err(|_| lnurl::LnurlError::AuthenticationFailed)?;

    // Derive hashing key using m/138'/0 path (as per LUD-05)
    let hashing_path = bitcoin::bip32::DerivationPath::from_str("m/138'/0")
        .map_err(|_| lnurl::LnurlError::AuthenticationFailed)?;

    let secp = bitcoin::secp256k1::Secp256k1::new();
    let hashing_key_xpriv = root
        .derive_priv(&secp, &hashing_path)
        .map_err(|_| lnurl::LnurlError::AuthenticationFailed)?;

    let hashing_key_bytes = hashing_key_xpriv.private_key.secret_bytes();

    let params = lnurl::LnurlAuthParams {
        domain,
        k1,
        callback,
        hashing_key: hashing_key_bytes,
    };

    let rt = ensure_runtime();
    rt.spawn(async move { lnurl::lnurl_auth(params).await })
        .await
        .unwrap()
}

#[uniffi::export]
pub fn validate_bitcoin_address(address: String) -> Result<ValidationResult, AddressError> {
    onchain::BitcoinAddressValidator::validate_address(&address)
}

#[uniffi::export]
pub fn serialized_extended_pubkey(xpub: String) -> Result<Vec<u8>, OnchainError> {
    onchain::serialized_extended_pubkey(&xpub)
}

#[uniffi::export]
pub fn generate_mnemonic(word_count: Option<WordCount>) -> Result<String, AddressError> {
    let external_word_count = word_count.map(|wc| wc.into());
    onchain::BitcoinAddressValidator::genenerate_mnemonic(external_word_count)
}

#[uniffi::export]
pub fn derive_bitcoin_address(
    mnemonic_phrase: String,
    derivation_path_str: Option<String>,
    network: Option<Network>,
    bip39_passphrase: Option<String>,
) -> Result<GetAddressResponse, AddressError> {
    onchain::BitcoinAddressValidator::derive_bitcoin_address(
        &mnemonic_phrase,
        derivation_path_str.as_deref(),
        network.map(|n| n.into()),
        bip39_passphrase.as_deref(),
    )
}

#[uniffi::export]
pub fn derive_bitcoin_addresses(
    mnemonic_phrase: String,
    derivation_path_str: Option<String>,
    network: Option<Network>,
    bip39_passphrase: Option<String>,
    is_change: Option<bool>,
    start_index: Option<u32>,
    count: Option<u32>,
) -> Result<GetAddressesResponse, AddressError> {
    onchain::BitcoinAddressValidator::derive_bitcoin_addresses(
        &mnemonic_phrase,
        derivation_path_str.as_deref(),
        network.map(|n| n.into()),
        bip39_passphrase.as_deref(),
        is_change,
        start_index,
        count,
    )
}

#[uniffi::export]
pub fn derive_private_key(
    mnemonic_phrase: String,
    derivation_path_str: Option<String>,
    network: Option<Network>,
    bip39_passphrase: Option<String>,
) -> Result<String, AddressError> {
    onchain::BitcoinAddressValidator::derive_private_key(
        &mnemonic_phrase,
        derivation_path_str.as_deref(),
        network.map(|n| n.into()),
        bip39_passphrase.as_deref(),
    )
}

#[uniffi::export]
pub fn derive_onchain_descriptor(
    mnemonic_phrase: String,
    network: Network,
    bip39_passphrase: Option<String>,
    account_type: AccountType,
    account_index: u32,
) -> Result<String, AddressError> {
    onchain::BitcoinAddressValidator::derive_onchain_descriptor(
        &mnemonic_phrase,
        network.into(),
        bip39_passphrase.as_deref(),
        account_type,
        account_index,
    )
}

#[uniffi::export]
pub fn validate_mnemonic(mnemonic_phrase: String) -> Result<(), AddressError> {
    onchain::BitcoinAddressValidator::validate_mnemonic(&mnemonic_phrase)
}

#[uniffi::export]
pub fn is_valid_bip39_word(word: String) -> bool {
    onchain::BitcoinAddressValidator::is_valid_bip39_word(&word)
}

#[uniffi::export]
pub fn get_bip39_suggestions(partial_word: String, limit: u32) -> Vec<String> {
    onchain::BitcoinAddressValidator::get_bip39_suggestions(&partial_word, limit as usize)
}

#[uniffi::export]
pub fn get_bip39_wordlist() -> Vec<String> {
    onchain::BitcoinAddressValidator::get_bip39_wordlist()
}

#[uniffi::export]
pub fn mnemonic_to_entropy(mnemonic_phrase: String) -> Result<Vec<u8>, AddressError> {
    onchain::BitcoinAddressValidator::mnemonic_to_entropy(&mnemonic_phrase)
}

#[uniffi::export]
pub fn entropy_to_mnemonic(entropy: Vec<u8>) -> Result<String, AddressError> {
    onchain::BitcoinAddressValidator::entropy_to_mnemonic(&entropy)
}

#[uniffi::export]
pub fn mnemonic_to_seed(
    mnemonic_phrase: String,
    passphrase: Option<String>,
) -> Result<Vec<u8>, AddressError> {
    onchain::BitcoinAddressValidator::mnemonic_to_seed(&mnemonic_phrase, passphrase.as_deref())
}

#[uniffi::export]
pub async fn check_sweepable_balances(
    mnemonic_phrase: String,
    network: Option<Network>,
    bip39_passphrase: Option<String>,
    electrum_url: String,
) -> Result<SweepableBalances, SweepError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        onchain::BitcoinAddressValidator::check_sweepable_balances(
            &mnemonic_phrase,
            network.unwrap_or(Network::Bitcoin).into(),
            bip39_passphrase.as_deref(),
            &electrum_url,
        )
        .await
    })
    .await
    .unwrap()
}

// One-time legacy React Native close recovery exports.
#[uniffi::export]
pub async fn scan_legacy_rn_native_segwit_recovery_funds(
    mnemonic_phrase: String,
    network: Option<Network>,
    electrum_url: String,
    index_limit: u32,
    bip39_passphrase: Option<String>,
) -> Result<LegacyRnCloseRecoveryScanResult, SweepError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        onchain::BitcoinAddressValidator::scan_legacy_rn_native_segwit_recovery_funds(
            &mnemonic_phrase,
            network.unwrap_or(Network::Bitcoin).into(),
            &electrum_url,
            index_limit,
            bip39_passphrase.as_deref(),
        )
        .await
    })
    .await
    .unwrap()
}

#[uniffi::export]
pub async fn prepare_legacy_rn_native_segwit_recovery_sweep(
    mnemonic_phrase: String,
    network: Option<Network>,
    electrum_url: String,
    destination_address: String,
    fee_rate_sats_per_vbyte: Option<u32>,
    index_limit: u32,
    bip39_passphrase: Option<String>,
) -> Result<LegacyRnCloseRecoverySweepPreview, SweepError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        onchain::BitcoinAddressValidator::prepare_legacy_rn_native_segwit_recovery_sweep(
            &mnemonic_phrase,
            network.unwrap_or(Network::Bitcoin).into(),
            &electrum_url,
            &destination_address,
            fee_rate_sats_per_vbyte,
            index_limit,
            bip39_passphrase.as_deref(),
        )
        .await
    })
    .await
    .unwrap()
}

#[uniffi::export]
pub async fn prepare_sweep_transaction(
    mnemonic_phrase: String,
    network: Option<Network>,
    bip39_passphrase: Option<String>,
    electrum_url: String,
    destination_address: String,
    fee_rate_sats_per_vbyte: Option<u32>,
) -> Result<SweepTransactionPreview, SweepError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        onchain::BitcoinAddressValidator::prepare_sweep_transaction(
            &mnemonic_phrase,
            network.unwrap_or(Network::Bitcoin).into(),
            bip39_passphrase.as_deref(),
            &electrum_url,
            &destination_address,
            fee_rate_sats_per_vbyte,
        )
        .await
    })
    .await
    .unwrap()
}

#[uniffi::export]
pub async fn broadcast_sweep_transaction(
    psbt: String,
    mnemonic_phrase: String,
    network: Option<Network>,
    bip39_passphrase: Option<String>,
    electrum_url: String,
) -> Result<SweepResult, SweepError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        onchain::BitcoinAddressValidator::broadcast_sweep_transaction(
            &psbt,
            &mnemonic_phrase,
            network.unwrap_or(Network::Bitcoin).into(),
            bip39_passphrase.as_deref(),
            &electrum_url,
        )
        .await
    })
    .await
    .unwrap()
}

#[uniffi::export]
pub fn init_db(base_path: String) -> Result<String, DbError> {
    // Initialize sync database state
    DB.get_or_init(|| StdMutex::new(DatabaseConnections { activity_db: None }));

    // Initialize async database state
    ASYNC_DB.get_or_init(|| TokioMutex::new(AsyncDatabaseConnections { blocktank_db: None }));

    // Create runtime for async operations
    let rt = ensure_runtime();
    // Create database connections
    let activity_db = ActivityDB::new(&format!("{}/activity.db", base_path))?;
    let blocktank_db = rt
        .block_on(async { BlocktankDB::new(&format!("{}/blocktank.db", base_path), None).await })?;
    modules::pubky_swaps::init(&base_path).map_err(|e| DbError::InitializationError {
        error_details: e.to_string(),
    })?;

    // Initialize sync database
    {
        let mut guard = DB.get().unwrap().lock().unwrap();
        guard.activity_db = Some(activity_db);
    }

    // Initialize async database
    {
        let async_db = ASYNC_DB.get().unwrap();
        rt.block_on(async {
            let mut guard = async_db.lock().await;
            guard.blocktank_db = Some(blocktank_db);
        });
    }

    Ok("Databases initialized successfully".to_string())
}

#[uniffi::export]
pub fn get_default_wallet_id() -> String {
    DEFAULT_WALLET_ID.to_string()
}

/// The default address gap limit used by account scanning and the xpub watcher.
/// Exposed so platforms reference one source of truth instead of hardcoding 20.
#[uniffi::export]
pub fn get_default_gap_limit() -> u32 {
    DEFAULT_GAP_LIMIT
}

/// Derive a stable, cross-platform `wallet_id` for a hardware (watch-only) wallet
/// from its account extended public keys. See `derive_wallet_id` in the activity
/// module for the exact derivation. Order of `xpubs` does not matter. Returns an
/// error if `device_type` is blank or `xpubs` is empty / has a blank entry.
#[uniffi::export]
pub fn derive_wallet_id(device_type: String, xpubs: Vec<String>) -> Result<String, ActivityError> {
    derive_wallet_id_inner(device_type, xpubs)
}

#[uniffi::export]
#[allow(clippy::too_many_arguments)]
pub fn get_activities(
    wallet_id: Option<String>,
    filter: Option<ActivityFilter>,
    tx_type: Option<PaymentType>,
    tags: Option<Vec<String>>,
    search: Option<String>,
    min_date: Option<u64>,
    max_date: Option<u64>,
    limit: Option<u32>,
    sort_direction: Option<SortDirection>,
) -> Result<Vec<Activity>, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.get_activities(
        wallet_id.as_deref(),
        filter,
        tx_type,
        tags,
        search,
        min_date,
        max_date,
        limit,
        sort_direction,
    )
}

#[uniffi::export]
pub fn upsert_activity(activity: Activity) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.upsert_activity(&activity)
}

/// Persist a successful outgoing RBF result, including its replacement fee rate, in one transaction.
/// Call after the node has returned the replacement txid; this function does not broadcast anything.
#[uniffi::export]
pub fn record_rbf_boost(
    wallet_id: String,
    original_activity_id: String,
    replacement_tx_id: String,
    fee_rate: u64,
) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.record_rbf_boost(
        &wallet_id,
        &original_activity_id,
        &replacement_tx_id,
        fee_rate,
    )
}

/// Merge a sync/event snapshot without overwriting a known fee rate for the same wallet and txid.
/// Generic upsert_activity/update_activity still accept explicit fee-rate corrections.
#[uniffi::export]
pub fn upsert_onchain_activity_preserving_fee_rate(
    activity: OnchainActivity,
) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.upsert_onchain_activity_preserving_fee_rate(&activity)
}

#[uniffi::export]
pub fn insert_activity(activity: Activity) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    match activity {
        Activity::Onchain(onchain) => db.insert_onchain_activity(&onchain),
        Activity::Lightning(lightning) => db.insert_lightning_activity(&lightning),
    }
}

#[uniffi::export]
pub fn update_activity(activity_id: String, activity: Activity) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    match activity {
        Activity::Onchain(onchain) => db.update_onchain_activity_by_id(&activity_id, &onchain),
        Activity::Lightning(lightning) => {
            db.update_lightning_activity_by_id(&activity_id, &lightning)
        }
    }
}

#[uniffi::export]
pub fn get_activity_by_id(
    wallet_id: String,
    activity_id: String,
) -> Result<Option<Activity>, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.get_activity_by_id(&wallet_id, &activity_id)
}

#[uniffi::export]
pub fn get_activity_by_tx_id(
    wallet_id: String,
    tx_id: String,
) -> Result<Option<OnchainActivity>, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.get_activity_by_tx_id(&wallet_id, &tx_id)
}

#[uniffi::export]
pub fn delete_activity_by_id(
    wallet_id: String,
    activity_id: String,
) -> Result<bool, ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.delete_activity_by_id(&wallet_id, &activity_id)
}

#[uniffi::export]
pub fn delete_activities_by_wallet_id(wallet_id: String) -> Result<u32, ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.delete_activities_by_wallet_id(&wallet_id)
}

#[uniffi::export]
pub fn add_tags(
    wallet_id: String,
    activity_id: String,
    tags: Vec<String>,
) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.add_tags(&wallet_id, &activity_id, &tags)
}

#[uniffi::export]
pub fn remove_tags(
    wallet_id: String,
    activity_id: String,
    tags: Vec<String>,
) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.remove_tags(&wallet_id, &activity_id, &tags)
}

#[uniffi::export]
pub fn get_tags(wallet_id: String, activity_id: String) -> Result<Vec<String>, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.get_tags(&wallet_id, &activity_id)
}

#[uniffi::export]
pub fn get_activities_by_tag(
    wallet_id: Option<String>,
    tag: String,
    limit: Option<u32>,
    sort_direction: Option<SortDirection>,
) -> Result<Vec<Activity>, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.get_activities_by_tag(wallet_id.as_deref(), &tag, limit, sort_direction)
}

#[uniffi::export]
pub fn get_all_unique_tags() -> Result<Vec<String>, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.get_all_unique_tags()
}

#[uniffi::export]
pub fn get_all_activities_tags() -> Result<Vec<ActivityTags>, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.get_all_activities_tags()
}

/// Activity tags for a single wallet scope, or every scope when `wallet_id` is `None`.
#[uniffi::export]
pub fn get_activities_tags(wallet_id: Option<String>) -> Result<Vec<ActivityTags>, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.get_activities_tags(wallet_id.as_deref())
}

#[uniffi::export]
pub fn upsert_tags(activity_tags: Vec<ActivityTags>) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.upsert_tags(&activity_tags)
}

#[uniffi::export]
pub fn add_pre_activity_metadata(
    pre_activity_metadata: PreActivityMetadata,
) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.add_pre_activity_metadata(&pre_activity_metadata)
}

#[uniffi::export]
pub fn add_pre_activity_metadata_tags(
    wallet_id: String,
    payment_id: String,
    tags: Vec<String>,
) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.add_pre_activity_metadata_tags(&wallet_id, &payment_id, &tags)
}

#[uniffi::export]
pub fn remove_pre_activity_metadata_tags(
    wallet_id: String,
    payment_id: String,
    tags: Vec<String>,
) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.remove_pre_activity_metadata_tags(&wallet_id, &payment_id, &tags)
}

#[uniffi::export]
pub fn reset_pre_activity_metadata_tags(
    wallet_id: String,
    payment_id: String,
) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.reset_pre_activity_metadata_tags(&wallet_id, &payment_id)
}

#[uniffi::export]
pub fn delete_pre_activity_metadata(
    wallet_id: String,
    payment_id: String,
) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.delete_pre_activity_metadata(&wallet_id, &payment_id)
}

#[uniffi::export]
pub fn upsert_pre_activity_metadata(
    pre_activity_metadata: Vec<PreActivityMetadata>,
) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.upsert_pre_activity_metadata(&pre_activity_metadata)
}

#[uniffi::export]
pub fn get_pre_activity_metadata(
    wallet_id: String,
    search_key: String,
    search_by_address: bool,
) -> Result<Option<PreActivityMetadata>, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.get_pre_activity_metadata(&wallet_id, &search_key, search_by_address)
}

#[uniffi::export]
pub fn get_all_pre_activity_metadata() -> Result<Vec<PreActivityMetadata>, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.get_all_pre_activity_metadata()
}

/// Pre-activity metadata for a single wallet scope, or every scope when `wallet_id` is `None`.
#[uniffi::export]
pub fn get_pre_activity_metadata_list(
    wallet_id: Option<String>,
) -> Result<Vec<PreActivityMetadata>, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.get_pre_activity_metadata_list(wallet_id.as_deref())
}

#[uniffi::export]
pub fn upsert_closed_channel(channel: ClosedChannelDetails) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.upsert_closed_channel(&channel)
}

#[uniffi::export]
pub fn upsert_closed_channels(channels: Vec<ClosedChannelDetails>) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.upsert_closed_channels(&channels)
}

#[uniffi::export]
pub fn upsert_onchain_activities(activities: Vec<OnchainActivity>) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.upsert_onchain_activities(&activities)
}

#[uniffi::export]
pub fn upsert_lightning_activities(
    activities: Vec<LightningActivity>,
) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.upsert_lightning_activities(&activities)
}

#[uniffi::export]
pub fn upsert_activities(activities: Vec<Activity>) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;

    let mut onchain_list: Vec<OnchainActivity> = Vec::new();
    let mut lightning_list: Vec<LightningActivity> = Vec::new();

    for activity in activities {
        match activity {
            Activity::Onchain(a) => onchain_list.push(a),
            Activity::Lightning(a) => lightning_list.push(a),
        }
    }

    if !onchain_list.is_empty() {
        db.upsert_onchain_activities(&onchain_list)?;
    }
    if !lightning_list.is_empty() {
        db.upsert_lightning_activities(&lightning_list)?;
    }

    Ok(())
}

#[uniffi::export]
pub fn get_closed_channel_by_id(
    channel_id: String,
) -> Result<Option<ClosedChannelDetails>, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.get_closed_channel_by_id(&channel_id)
}

#[uniffi::export]
pub fn get_all_closed_channels(
    sort_direction: Option<SortDirection>,
) -> Result<Vec<ClosedChannelDetails>, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.get_all_closed_channels(sort_direction)
}

#[uniffi::export]
pub fn remove_closed_channel_by_id(channel_id: String) -> Result<bool, ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.remove_closed_channel_by_id(&channel_id)
}

#[uniffi::export]
pub fn wipe_all_closed_channels() -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.wipe_all_closed_channels()
}

#[uniffi::export]
pub async fn update_blocktank_url(new_url: String) -> Result<(), BlocktankError> {
    let rt = ensure_runtime();
    // Use spawn_blocking instead of block_on to avoid deadlocks
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let mut guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_mut()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;
        db.update_blocktank_url(&new_url).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn get_info(refresh: Option<bool>) -> Result<Option<IBtInfo>, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        if refresh.unwrap_or(false) {
            Ok(Some(db.fetch_and_store_info().await?.into()))
        } else {
            let info = db.get_info().await?;
            Ok(info.map(|info| info.into()))
        }
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn create_order(
    lsp_balance_sat: u64,
    channel_expiry_weeks: u32,
    options: Option<CreateOrderOptions>,
) -> Result<IBtOrder, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        // Convert the options to the external type using .into()
        let external_options = options.map(|opt| opt.into());

        // Convert the result to our local IBtOrder type
        db.create_and_store_order(lsp_balance_sat, channel_expiry_weeks, external_options)
            .await
            .map(|order| order.into())
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn open_channel(
    order_id: String,
    connection_string: String,
) -> Result<IBtOrder, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        db.open_channel(order_id, connection_string)
            .await
            .map(|order| order.into())
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn get_orders(
    order_ids: Option<Vec<String>>,
    filter: Option<BtOrderState2>,
    refresh: bool,
) -> Result<Vec<IBtOrder>, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        // If refresh is true and we have order_ids, refresh those specific orders
        if refresh && order_ids.is_some() {
            let ids = order_ids.unwrap();
            db.refresh_orders(&ids)
                .await
                .map(|orders| orders.into_iter().map(|order| order.into()).collect())
        } else {
            // Otherwise get orders from the database
            db.get_orders(order_ids.as_deref(), filter.map(|f| f.into()))
                .await
                .map(|orders| orders.into_iter().map(|order| order.into()).collect())
        }
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

/// Refresh all active orders in the database with latest data from the LSP
#[uniffi::export]
pub async fn refresh_active_orders() -> Result<Vec<IBtOrder>, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;
        db.refresh_active_orders()
            .await
            .map(|orders| orders.into_iter().map(|order| order.into()).collect())
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn get_min_zero_conf_tx_fee(
    order_id: String,
) -> Result<IBt0ConfMinTxFeeWindow, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        db.get_min_zero_conf_tx_fee(order_id)
            .await
            .map(|fee| fee.into())
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn estimate_order_fee(
    lsp_balance_sat: u64,
    channel_expiry_weeks: u32,
    options: Option<CreateOrderOptions>,
) -> Result<IBtEstimateFeeResponse, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        let external_options = options.map(|opt| opt.into());

        db.estimate_order_fee(lsp_balance_sat, channel_expiry_weeks, external_options)
            .await
            .map(|response| response.into())
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn estimate_order_fee_full(
    lsp_balance_sat: u64,
    channel_expiry_weeks: u32,
    options: Option<CreateOrderOptions>,
) -> Result<IBtEstimateFeeResponse2, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        let external_options = options.map(|opt| opt.into());

        db.estimate_order_fee_full(lsp_balance_sat, channel_expiry_weeks, external_options)
            .await
            .map(|response| response.into())
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn create_cjit_entry(
    channel_size_sat: u64,
    invoice_sat: u64,
    invoice_description: String,
    node_id: String,
    channel_expiry_weeks: u32,
    options: Option<CreateCjitOptions>,
) -> Result<ICJitEntry, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        let external_options = options.map(|opt| opt.into());

        db.create_cjit_entry(
            channel_size_sat,
            invoice_sat,
            &invoice_description,
            &node_id,
            channel_expiry_weeks,
            external_options,
        )
        .await
        .map(|entry| entry.into())
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn get_cjit_entries(
    entry_ids: Option<Vec<String>>,
    filter: Option<CJitStateEnum>,
    refresh: bool,
) -> Result<Vec<ICJitEntry>, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        // If refresh is true and we have entry_ids, refresh those specific entries
        if refresh && entry_ids.is_some() {
            let entries = entry_ids.unwrap();
            // Since we don't have a bulk refresh method for CJIT entries,
            // we'll refresh them one by one
            let mut results = Vec::new();
            for entry_id in entries {
                if let Ok(entry) = db.refresh_cjit_entry(&entry_id).await {
                    results.push(entry);
                }
            }
            Ok(results.into_iter().map(|entry| entry.into()).collect())
        } else {
            // Otherwise get entries from the database
            db.get_cjit_entries(entry_ids.as_deref(), filter.map(|f| f.into()))
                .await
                .map(|entries| entries.into_iter().map(|entry| entry.into()).collect())
        }
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

/// Refresh all active CJIT entries in the database with latest data from the LSP
#[uniffi::export]
pub async fn refresh_active_cjit_entries() -> Result<Vec<ICJitEntry>, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;
        db.refresh_active_cjit_entries()
            .await
            .map(|entries| entries.into_iter().map(|entry| entry.into()).collect())
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn register_device(
    device_token: String,
    public_key: String,
    features: Vec<String>,
    node_id: String,
    iso_timestamp: String,
    signature: String,
    is_production: Option<bool>,
    custom_url: Option<String>,
) -> Result<String, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        db.register_device(
            &device_token,
            &public_key,
            &features,
            &node_id,
            &iso_timestamp,
            &signature,
            is_production,
            custom_url.as_deref(),
        )
        .await
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn test_notification(
    device_token: String,
    secret_message: String,
    notification_type: Option<String>,
    custom_url: Option<String>,
) -> Result<String, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        db.test_notification(
            &device_token,
            &secret_message,
            notification_type.as_deref(),
            custom_url.as_deref(),
        )
        .await
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn gift_pay(invoice: String) -> Result<IGift, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        db.gift_pay(&invoice).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn gift_order(client_node_id: String, code: String) -> Result<IGift, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        db.gift_order(&client_node_id, &code).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn get_gift(gift_id: String) -> Result<IGift, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        db.get_gift(&gift_id).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn get_payment(payment_id: String) -> Result<IBtBolt11Invoice, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        db.get_payment(&payment_id)
            .await
            .map(|payment| payment.into())
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

/// `auth` is the `user:password` basic auth for Blocktank servers that protect the regtest routes.
#[uniffi::export(default(auth = None))]
pub async fn regtest_mine(count: Option<u32>, auth: Option<String>) -> Result<(), BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        db.regtest_mine(count, auth.as_deref()).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

/// `auth` is the `user:password` basic auth for Blocktank servers that protect the regtest routes.
#[uniffi::export(default(auth = None))]
pub async fn regtest_deposit(
    address: String,
    amount_sat: Option<u64>,
    auth: Option<String>,
) -> Result<String, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        db.regtest_deposit(&address, amount_sat, auth.as_deref())
            .await
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

/// `auth` is the `user:password` basic auth for Blocktank servers that protect the regtest routes.
#[uniffi::export(default(auth = None))]
pub async fn regtest_pay(
    invoice: String,
    amount_sat: Option<u64>,
    auth: Option<String>,
) -> Result<String, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        db.regtest_pay(&invoice, amount_sat, auth.as_deref()).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

/// `auth` is the `user:password` basic auth for Blocktank servers that protect the regtest routes.
#[uniffi::export(default(auth = None))]
pub async fn regtest_get_payment(
    payment_id: String,
    auth: Option<String>,
) -> Result<IBtBolt11Invoice, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        db.regtest_get_payment(&payment_id, auth.as_deref())
            .await
            .map(|invoice| invoice.into())
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

/// `auth` is the `user:password` basic auth for Blocktank servers that protect the regtest routes.
#[uniffi::export(default(auth = None))]
pub async fn regtest_close_channel(
    funding_tx_id: String,
    vout: u32,
    force_close_after_s: Option<u64>,
    auth: Option<String>,
) -> Result<String, BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        db.regtest_close_channel(&funding_tx_id, vout, force_close_after_s, auth.as_deref())
            .await
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub fn activity_wipe_all() -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.wipe_all()
}

#[uniffi::export]
pub fn is_address_used(address: String) -> Result<bool, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.is_address_used(&address)
}

#[uniffi::export]
pub fn mark_activity_as_seen(
    wallet_id: String,
    activity_id: String,
    seen_at: u64,
) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.mark_activity_as_seen(&wallet_id, &activity_id, seen_at)
}

#[uniffi::export]
pub fn upsert_transaction_details(
    details_list: Vec<TransactionDetails>,
) -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.upsert_transaction_details(&details_list)
}

#[uniffi::export]
pub fn get_transaction_details(
    wallet_id: String,
    tx_id: String,
) -> Result<Option<TransactionDetails>, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.get_transaction_details(&wallet_id, &tx_id)
}

#[uniffi::export]
pub fn get_all_transaction_details() -> Result<Vec<TransactionDetails>, ActivityError> {
    let guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_ref()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.get_all_transaction_details()
}

#[uniffi::export]
pub fn delete_transaction_details(wallet_id: String, tx_id: String) -> Result<bool, ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.delete_transaction_details(&wallet_id, &tx_id)
}

#[uniffi::export]
pub fn wipe_all_transaction_details() -> Result<(), ActivityError> {
    let mut guard = get_activity_db()?;
    let db = guard
        .activity_db
        .as_mut()
        .ok_or(ActivityError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
    db.wipe_all_transaction_details()
}

#[uniffi::export]
pub async fn blocktank_remove_all_orders() -> Result<(), BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;
        db.remove_all_orders().await
    })
    .await
    .unwrap()
}

#[uniffi::export]
pub async fn blocktank_remove_all_cjit_entries() -> Result<(), BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;
        db.remove_all_cjit_entries().await
    })
    .await
    .unwrap()
}

#[uniffi::export]
pub async fn blocktank_wipe_all() -> Result<(), BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;
        db.wipe_all().await
    })
    .await
    .unwrap()
}

#[uniffi::export]
pub async fn upsert_info(info: IBtInfo) -> Result<(), BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;
        let external_info: rust_blocktank_client::IBtInfo = info.into();
        db.upsert_info(&external_info).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn upsert_orders(orders: Vec<IBtOrder>) -> Result<(), BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        let external_orders: Vec<rust_blocktank_client::IBtOrder> =
            orders.into_iter().map(|order| order.into()).collect();
        db.upsert_orders(&external_orders).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn upsert_cjit_entries(entries: Vec<ICJitEntry>) -> Result<(), BlocktankError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(BlocktankError::ConnectionError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(BlocktankError::ConnectionError {
                error_details: "Database not initialized. Call init_db first.".to_string(),
            })?;

        let external_entries: Vec<rust_blocktank_client::ICJitEntry> =
            entries.into_iter().map(|e| e.into()).collect();
        db.upsert_cjit_entries(&external_entries).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(BlocktankError::ConnectionError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn wipe_all_databases() -> Result<String, DbError> {
    let rt = ensure_runtime();

    // Wipe activity database - require it to be initialized
    {
        let cell = DB.get().ok_or(DbError::InitializationError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let mut guard = cell.lock().unwrap();
        let db = guard
            .activity_db
            .as_mut()
            .ok_or(DbError::InitializationError {
                error_details: "Activity database not initialized. Call init_db first.".to_string(),
            })?;
        db.wipe_all().map_err(|e| DbError::InitializationError {
            error_details: format!("Failed to wipe activity database: {}", e),
        })?;
    }

    // Wipe blocktank database - require it to be initialized
    rt.spawn(async move {
        let cell = ASYNC_DB.get().ok_or(DbError::InitializationError {
            error_details: "Database not initialized. Call init_db first.".to_string(),
        })?;
        let guard = cell.lock().await;
        let db = guard
            .blocktank_db
            .as_ref()
            .ok_or(DbError::InitializationError {
                error_details: "Blocktank database not initialized. Call init_db first."
                    .to_string(),
            })?;
        db.wipe_all()
            .await
            .map_err(|e| DbError::InitializationError {
                error_details: format!("Failed to wipe blocktank database: {}", e),
            })?;
        Ok::<(), DbError>(())
    })
    .await
    .unwrap()?;

    Ok("All databases wiped successfully".to_string())
}

#[uniffi::export]
pub fn calculate_channel_liquidity_options(
    params: ChannelLiquidityParams,
) -> ChannelLiquidityOptions {
    crate::modules::blocktank::calculate_channel_liquidity_options(params)
}

#[uniffi::export]
pub fn get_default_lsp_balance(params: DefaultLspBalanceParams) -> u64 {
    crate::modules::blocktank::get_default_lsp_balance(params)
}

// ============================================================================
// Pubky Functions
// ============================================================================

#[uniffi::export]
pub fn resolve_pubky_url(uri: String) -> Result<String, PubkyError> {
    crate::modules::pubky::resolve_pubky_url(uri)
}

#[uniffi::export]
pub async fn fetch_pubky_file(uri: String) -> Result<Vec<u8>, PubkyError> {
    let rt = ensure_runtime();
    rt.spawn(async move { crate::modules::pubky::fetch_pubky_file(uri).await })
        .await
        .unwrap_or_else(|e| {
            Err(PubkyError::ResolutionFailed {
                reason: format!("Runtime error: {}", e),
            })
        })
}

#[uniffi::export]
pub async fn start_pubky_auth(caps: String) -> Result<String, PubkyError> {
    let rt = ensure_runtime();
    rt.spawn(async move { crate::modules::pubky::start_pubky_auth(caps).await })
        .await
        .unwrap_or_else(|e| {
            Err(PubkyError::AuthFailed {
                reason: format!("Runtime error: {}", e),
            })
        })
}

#[uniffi::export]
pub async fn cancel_pubky_auth() -> Result<(), PubkyError> {
    let rt = ensure_runtime();
    rt.spawn(async move { crate::modules::pubky::cancel_pubky_auth().await })
        .await
        .unwrap_or_else(|e| {
            Err(PubkyError::AuthFailed {
                reason: format!("Runtime error: {}", e),
            })
        })
}

#[uniffi::export]
pub async fn complete_pubky_auth() -> Result<String, PubkyError> {
    let rt = ensure_runtime();
    rt.spawn(async move { crate::modules::pubky::complete_pubky_auth().await })
        .await
        .unwrap_or_else(|e| {
            Err(PubkyError::AuthFailed {
                reason: format!("Runtime error: {}", e),
            })
        })
}

#[uniffi::export]
pub fn parse_pubky_auth_url(auth_url: String) -> Result<PubkyAuthDetails, PubkyError> {
    crate::modules::pubky::parse_pubky_auth_url(auth_url)
}

/// Approve a Pubky cookie auth URL with the identity's key and post its
/// AuthToken to the relay. A grant URL is refused with `InvalidInput`: approve
/// it with `pubky_approve_grant_auth`, which checks its client id and
/// capabilities.
#[uniffi::export]
pub async fn approve_pubky_auth(
    auth_url: String,
    secret_key_hex: String,
) -> Result<(), PubkyError> {
    let rt = ensure_runtime();
    rt.spawn(
        async move { crate::modules::pubky::approve_pubky_auth(auth_url, secret_key_hex).await },
    )
    .await
    .unwrap_or_else(|e| {
        Err(PubkyError::AuthFailed {
            reason: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn fetch_pubky_profile(public_key: String) -> Result<PubkyProfile, PubkyError> {
    let rt = ensure_runtime();
    rt.spawn(async move { crate::modules::pubky::fetch_pubky_profile(public_key).await })
        .await
        .unwrap_or_else(|e| {
            Err(PubkyError::FetchFailed {
                reason: format!("Runtime error: {}", e),
            })
        })
}

#[uniffi::export]
pub async fn fetch_pubky_contacts(public_key: String) -> Result<Vec<String>, PubkyError> {
    let rt = ensure_runtime();
    rt.spawn(async move { crate::modules::pubky::fetch_pubky_contacts(public_key).await })
        .await
        .unwrap_or_else(|e| {
            Err(PubkyError::FetchFailed {
                reason: format!("Runtime error: {}", e),
            })
        })
}

#[uniffi::export]
pub async fn fetch_pubky_file_string(uri: String) -> Result<String, PubkyError> {
    let rt = ensure_runtime();
    rt.spawn(async move { crate::modules::pubky::fetch_pubky_file_string(uri).await })
        .await
        .unwrap_or_else(|e| {
            Err(PubkyError::FetchFailed {
                reason: format!("Runtime error: {}", e),
            })
        })
}

#[uniffi::export]
pub fn derive_pubky_secret_key(seed: Vec<u8>) -> Result<String, PubkyError> {
    crate::modules::pubky::derive_pubky_secret_key(seed)
}

#[uniffi::export]
pub fn pubky_public_key_from_secret(secret_key_hex: String) -> Result<String, PubkyError> {
    crate::modules::pubky::pubky_public_key_from_secret(secret_key_hex)
}

#[uniffi::export]
pub async fn pubky_sign_up(
    secret_key_hex: String,
    homeserver_public_key_z32: String,
    signup_code: Option<String>,
) -> Result<String, PubkyError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        crate::modules::pubky::pubky_sign_up(secret_key_hex, homeserver_public_key_z32, signup_code)
            .await
    })
    .await
    .unwrap_or_else(|e| {
        Err(PubkyError::AuthFailed {
            reason: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn pubky_sign_in(secret_key_hex: String) -> Result<String, PubkyError> {
    let rt = ensure_runtime();
    rt.spawn(async move { crate::modules::pubky::pubky_sign_in(secret_key_hex).await })
        .await
        .unwrap_or_else(|e| {
            Err(PubkyError::AuthFailed {
                reason: format!("Runtime error: {}", e),
            })
        })
}

#[uniffi::export]
pub async fn pubky_session_put(
    session_secret: String,
    path: String,
    content: Vec<u8>,
) -> Result<(), PubkyError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        crate::modules::pubky::pubky_session_put(session_secret, path, content).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(PubkyError::WriteFailed {
            reason: format!("Runtime error: {}", e),
        })
    })
}

/// Read a file of at most `max_bytes` (capped at 5 MiB) through the user's
/// session, `/priv/` paths included. `None` only for a missing file; a refusal
/// is an error.
#[uniffi::export]
pub async fn pubky_session_get(
    session_secret: String,
    path: String,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, PubkyError> {
    read_pubky(crate::modules::pubky::pubky_session_get(
        session_secret,
        path,
        max_bytes,
    ))
    .await
}

#[uniffi::export]
pub async fn pubky_session_delete(session_secret: String, path: String) -> Result<(), PubkyError> {
    let rt = ensure_runtime();
    rt.spawn(async move { crate::modules::pubky::pubky_session_delete(session_secret, path).await })
        .await
        .unwrap_or_else(|e| {
            Err(PubkyError::WriteFailed {
                reason: format!("Runtime error: {}", e),
            })
        })
}

#[uniffi::export]
pub async fn pubky_put_with_secret_key(
    secret_key_hex: String,
    path: String,
    content: Vec<u8>,
) -> Result<(), PubkyError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        crate::modules::pubky::pubky_put_with_secret_key(secret_key_hex, path, content).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(PubkyError::WriteFailed {
            reason: format!("Runtime error: {}", e),
        })
    })
}

#[uniffi::export]
pub async fn pubky_session_list(
    session_secret: String,
    dir_path: String,
) -> Result<Vec<String>, PubkyError> {
    let rt = ensure_runtime();
    rt.spawn(
        async move { crate::modules::pubky::pubky_session_list(session_secret, dir_path).await },
    )
    .await
    .unwrap_or_else(|e| {
        Err(PubkyError::FetchFailed {
            reason: format!("Runtime error: {}", e),
        })
    })
}

// ============================================================================
// Pubky identity: grant sessions, Ring approval, profiles and keys
// (ported from Paykit v0.1)
// ============================================================================

/// Run a Pubky call on the shared runtime.
async fn spawn_pubky<T, E, F>(future: F, runtime_error: fn(String) -> E) -> Result<T, E>
where
    T: Send + 'static,
    E: Send + 'static,
    F: std::future::Future<Output = Result<T, E>> + Send + 'static,
{
    ensure_runtime()
        .spawn(future)
        .await
        .unwrap_or_else(|e| Err(runtime_error(format!("Runtime error: {e}"))))
}

/// Run a Pubky read on the shared runtime, stopped when the caller drops the
/// call (a cancelled Kotlin coroutine), so it issues no more requests. Swift
/// bindings keep awaiting a cancelled task's call, so its read runs to the end.
/// Writes and grant requests use [`spawn_pubky`] and run to the end.
async fn read_pubky<T, F>(future: F) -> Result<T, PubkyError>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T, PubkyError>> + Send + 'static,
{
    struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
    impl<T> Drop for AbortOnDrop<T> {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let mut task = AbortOnDrop(ensure_runtime().spawn(future));
    (&mut task.0)
        .await
        .unwrap_or_else(|e| Err(pubky_runtime_error(format!("Runtime error: {e}"))))
}

fn pubky_runtime_error(reason: String) -> PubkyError {
    PubkyError::Transport { reason }
}

fn companion_runtime_error(reason: String) -> PubkyCompanionClaimError {
    PubkyCompanionClaimError::AuthorizationFailure { reason }
}

/// Return the default Pubky client settings.
#[uniffi::export]
pub fn default_pubky_client_config() -> PubkyClientConfig {
    crate::modules::pubky::default_pubky_client_config()
}

/// Replace the shared Pubky client (timeout, local testnet host, auth relay).
/// Call it once at startup, before other Pubky calls.
#[uniffi::export]
pub async fn pubky_configure_client(config: PubkyClientConfig) -> Result<(), PubkyError> {
    spawn_pubky(
        crate::modules::pubky::pubky_configure_client(config),
        pubky_runtime_error,
    )
    .await
}

/// Derive the wallet's Pubky identity secret key (hex) from its BIP39 mnemonic:
/// the first 32 bytes of the seed with an empty passphrase, as Pubky Ring and
/// Paykit v0.1 derive it.
#[uniffi::export]
pub fn pubky_secret_key_from_mnemonic(mnemonic_phrase: String) -> Result<String, PubkyError> {
    crate::modules::pubky::pubky_secret_key_from_mnemonic(mnemonic_phrase)
}

/// Normalize raw z32 or `pubky...` public-key text to `pubky`-prefixed form.
#[uniffi::export]
pub fn normalize_pubky_public_key(value: String) -> Result<String, PubkyError> {
    crate::modules::pubky::normalize_pubky_public_key(value)
}

/// Normalize raw z32 or `pubky...` public-key text to raw z32 form.
#[uniffi::export]
pub fn raw_pubky_public_key(value: String) -> Result<String, PubkyError> {
    crate::modules::pubky::raw_pubky_public_key(value)
}

/// Shorten a public key to `pubky` plus its first and last six characters.
#[uniffi::export]
pub fn redacted_pubky_public_key(value: String) -> Result<String, PubkyError> {
    crate::modules::pubky::redacted_pubky_public_key(value)
}

/// Return the 32 raw bytes of a z32 or `pubky...` public key.
#[uniffi::export]
pub fn pubky_public_key_to_bytes(value: String) -> Result<Vec<u8>, PubkyError> {
    crate::modules::pubky::pubky_public_key_to_bytes(value)
}

/// Return the raw z32 public key for 32 public-key bytes.
#[uniffi::export]
pub fn pubky_public_key_from_bytes(bytes: Vec<u8>) -> Result<String, PubkyError> {
    crate::modules::pubky::pubky_public_key_from_bytes(bytes)
}

/// Sign up on a homeserver and return a grant session with exactly `capabilities`.
#[uniffi::export]
pub async fn pubky_grant_sign_up(
    secret_key_hex: String,
    homeserver_public_key: String,
    signup_code: Option<String>,
    client_id: String,
    capabilities: String,
) -> Result<PubkyGrantSession, PubkyError> {
    spawn_pubky(
        crate::modules::pubky::pubky_grant_sign_up(
            secret_key_hex,
            homeserver_public_key,
            signup_code,
            client_id,
            capabilities,
        ),
        pubky_runtime_error,
    )
    .await
}

/// Sign in with the identity's secret key and return a grant session with
/// exactly `capabilities`.
#[uniffi::export]
pub async fn pubky_grant_sign_in(
    secret_key_hex: String,
    client_id: String,
    capabilities: String,
) -> Result<PubkyGrantSession, PubkyError> {
    spawn_pubky(
        crate::modules::pubky::pubky_grant_sign_in(secret_key_hex, client_id, capabilities),
        pubky_runtime_error,
    )
    .await
}

/// Restore a stored grant session secret (including Paykit v0.1's) and check
/// its client ID, capabilities and, when given, its identity key.
#[uniffi::export]
pub async fn pubky_import_grant_session(
    session_secret: String,
    client_id: String,
    capabilities: String,
    secret_key_hex: Option<String>,
) -> Result<PubkyGrantSession, PubkyError> {
    spawn_pubky(
        crate::modules::pubky::pubky_import_grant_session(
            session_secret,
            client_id,
            capabilities,
            secret_key_hex,
        ),
        pubky_runtime_error,
    )
    .await
}

/// Revoke the grant behind a session secret, as sign-out.
#[uniffi::export]
pub async fn pubky_revoke_grant_session(
    session_secret: String,
    client_id: String,
) -> Result<(), PubkyError> {
    spawn_pubky(
        crate::modules::pubky::pubky_revoke_grant_session(session_secret, client_id),
        pubky_runtime_error,
    )
    .await
}

/// Rebroadcast the newest signed identity record of a public key, unchanged.
/// Returns `false` when no record was found.
#[uniffi::export]
pub async fn pubky_republish_identity(public_key: String) -> Result<bool, PubkyError> {
    spawn_pubky(
        crate::modules::pubky::pubky_republish_identity(public_key),
        pubky_runtime_error,
    )
    .await
}

/// Approve a Pubky grant auth URL after checking its capabilities, client ID
/// and signup homeserver.
#[uniffi::export]
pub async fn pubky_approve_grant_auth(
    auth_url: String,
    expected_capabilities: String,
    client_id: String,
    secret_key_hex: String,
) -> Result<(), PubkyError> {
    spawn_pubky(
        crate::modules::pubky::pubky_approve_grant_auth(
            auth_url,
            expected_capabilities,
            client_id,
            secret_key_hex,
        ),
        pubky_runtime_error,
    )
    .await
}

/// Start a grant auth request for a signer (Pubky Ring or the app) to approve,
/// returning its URL, client key and secret. Pass an earlier request's
/// `client_secret_key` and `auth_secret` to start it again after a restart.
#[uniffi::export]
pub async fn pubky_start_grant_auth(
    capabilities: String,
    client_id: String,
    client_secret_key: Option<String>,
    auth_secret: Option<Vec<u8>>,
) -> Result<PubkyGrantAuthRequest, PubkyError> {
    spawn_pubky(
        crate::modules::pubky::pubky_start_grant_auth(
            capabilities,
            client_id,
            client_secret_key,
            auth_secret,
        ),
        pubky_runtime_error,
    )
    .await
}

/// Wait up to `timeout_secs` (1 to 600) for the approval of a started grant
/// auth request and return its grant session.
#[uniffi::export]
pub async fn pubky_await_grant_auth(
    request_id: String,
    timeout_secs: u64,
) -> Result<PubkyGrantSession, PubkyError> {
    spawn_pubky(
        crate::modules::pubky::pubky_await_grant_auth(request_id, timeout_secs),
        pubky_runtime_error,
    )
    .await
}

/// Drop a started grant auth request, once it stopped reading its relay inbox.
/// Returns whether the request was still known: waiting, or keeping its result
/// for later awaits.
#[uniffi::export]
pub async fn pubky_cancel_grant_auth(request_id: String) -> bool {
    ensure_runtime()
        .spawn(crate::modules::pubky::pubky_cancel_grant_auth(request_id))
        .await
        .unwrap_or(false)
}

/// Deliver a signed app-defined claim, then approve a Pubky grant auth URL.
#[uniffi::export]
pub async fn pubky_approve_auth_with_companion_claim(
    auth_url: String,
    expected_capabilities: String,
    client_id: String,
    secret_key_hex: String,
    claim: PubkyAuthCompanionClaim,
) -> Result<(), PubkyCompanionClaimError> {
    spawn_pubky(
        crate::modules::pubky::pubky_approve_auth_with_companion_claim(
            auth_url,
            expected_capabilities,
            client_id,
            secret_key_hex,
            claim,
        ),
        companion_runtime_error,
    )
    .await
}

/// Session capabilities the Pubky app profile calls need.
#[uniffi::export]
pub fn pubky_app_profile_session_capabilities() -> String {
    crate::modules::pubky::pubky_app_profile_session_capabilities()
}

/// Fetch a Pubky app profile with its revision, or `None` when there is none.
/// Pass `session_secret` when `public_key` is the signed-in identity.
#[uniffi::export]
pub async fn fetch_pubky_profile_with_revision(
    public_key: String,
    session_secret: Option<String>,
) -> Result<Option<PubkyProfileSnapshot>, PubkyError> {
    read_pubky(crate::modules::pubky::fetch_pubky_profile_with_revision(
        public_key,
        session_secret,
    ))
    .await
}

/// Apply `update` to the signed-in identity's Pubky app profile.
#[uniffi::export]
pub async fn publish_pubky_profile(
    session_secret: String,
    update: PubkyProfileUpdate,
    expected_revision: Option<String>,
) -> Result<PubkyProfileSnapshot, PubkyError> {
    spawn_pubky(
        crate::modules::pubky::publish_pubky_profile(session_secret, update, expected_revision),
        pubky_runtime_error,
    )
    .await
}

/// Delete the signed-in identity's Pubky app profile at the revision it was read at.
#[uniffi::export]
pub async fn delete_pubky_profile(
    session_secret: String,
    expected_revision: String,
) -> Result<(), PubkyError> {
    spawn_pubky(
        crate::modules::pubky::delete_pubky_profile(session_secret, expected_revision),
        pubky_runtime_error,
    )
    .await
}

/// Upload avatar bytes and return the file URI to set as the profile `image`.
#[uniffi::export]
pub async fn upload_pubky_app_avatar(
    session_secret: String,
    bytes: Vec<u8>,
    content_type: String,
) -> Result<String, PubkyError> {
    spawn_pubky(
        crate::modules::pubky::upload_pubky_app_avatar(session_secret, bytes, content_type),
        pubky_runtime_error,
    )
    .await
}

/// Fetch the public keys an identity follows. Pass `session_secret` when
/// `public_key` is the signed-in identity.
#[uniffi::export]
pub async fn fetch_pubky_follows(
    public_key: String,
    max_entries: u32,
    session_secret: Option<String>,
) -> Result<Vec<String>, PubkyError> {
    read_pubky(crate::modules::pubky::fetch_pubky_follows(
        public_key,
        max_entries,
        session_secret,
    ))
    .await
}

/// Fetch a public `pubky://` file of at most `max_bytes` (capped at 5 MiB), or
/// `None` when it is missing.
#[uniffi::export]
pub async fn fetch_pubky_file_bounded(
    uri: String,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, PubkyError> {
    read_pubky(crate::modules::pubky::fetch_pubky_file_bounded(
        uri, max_bytes,
    ))
    .await
}

/// List one page (1 to 100 entries) of a public Pubky directory of any identity.
#[uniffi::export]
pub async fn list_pubky_directory_page(
    uri: String,
    cursor: Option<String>,
    limit: u16,
) -> Result<Vec<String>, PubkyError> {
    read_pubky(crate::modules::pubky::list_pubky_directory_page(
        uri, cursor, limit,
    ))
    .await
}

// ============================================================================
// Wake Functions
// ============================================================================

/// Generate the secp256k1 key pair wakes are encrypted to.
#[uniffi::export]
pub fn wake_generate_keypair() -> Result<WakeKeyPair, WakeError> {
    crate::modules::wake::wake_generate_keypair()
}

/// Generate a device secret (`wkd_...`), the bearer credential of the device routes.
#[uniffi::export]
pub fn wake_generate_device_secret() -> Result<WakeDeviceSecret, WakeError> {
    crate::modules::wake::wake_generate_device_secret()
}

/// Generate an install id (22 base64url characters), stable for the life of the install.
#[uniffi::export]
pub fn wake_generate_install_id() -> String {
    crate::modules::wake::wake_generate_install_id()
}

/// Validate a registration and build the message every identity signs.
/// `timestamp` defaults to now, or one past the last default in this process when that is later.
#[uniffi::export]
#[allow(clippy::too_many_arguments)]
pub fn wake_prepare_registration(
    audience: String,
    app: String,
    install_id: String,
    platform: WakePlatform,
    environment: WakeEnvironment,
    push_token: String,
    encryption_public_key: String,
    secret_sha256: String,
    identities: Vec<String>,
    topics: Vec<String>,
    timestamp: Option<u64>,
) -> Result<WakeRegistrationRequest, WakeError> {
    crate::modules::wake::wake_prepare_registration(
        audience,
        app,
        install_id,
        platform,
        environment,
        push_token,
        encryption_public_key,
        secret_sha256,
        identities,
        topics,
        timestamp,
    )
}

/// Sign a registration message with a pubky secret key (hex). Returns 128 hex characters.
#[uniffi::export]
pub fn wake_sign_pubky_proof(secret_key_hex: String, message: String) -> Result<String, WakeError> {
    crate::modules::wake::wake_sign_pubky_proof(secret_key_hex, message)
}

/// Find and decrypt the wake in a delivered push (the APNs payload or the FCM data map as JSON).
#[uniffi::export]
pub fn wake_decrypt_push(
    secret_key_hex: String,
    push_json: String,
) -> Result<WakeEnvelope, WakeError> {
    crate::modules::wake::wake_decrypt_push(secret_key_hex, push_json)
}

/// Decrypt a legacy (v0) envelope from its four fields.
#[uniffi::export]
pub fn wake_decrypt_v0(
    secret_key_hex: String,
    cipher: String,
    iv: String,
    tag: String,
    public_key: String,
) -> Result<WakeEnvelope, WakeError> {
    crate::modules::wake::wake_decrypt_v0(secret_key_hex, cipher, iv, tag, public_key)
}

/// Decrypt a v1 container given as JSON.
#[uniffi::export]
pub fn wake_decrypt_v1(
    secret_key_hex: String,
    container_json: String,
) -> Result<WakeEnvelope, WakeError> {
    crate::modules::wake::wake_decrypt_v1(secret_key_hex, container_json)
}

/// Read the gateway's audience, clock and version.
#[uniffi::export]
pub async fn wake_server_info(gateway_url: String) -> Result<WakeServerInfo, WakeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { crate::modules::wake::wake_server_info(gateway_url).await })
        .await
        .unwrap_or_else(|e| {
            Err(WakeError::RequestFailed {
                reason: format!("Runtime error: {}", e),
            })
        })
}

/// Register the device, or update its registration, with one proof per identity.
#[uniffi::export]
pub async fn wake_register(
    gateway_url: String,
    request: WakeRegistrationRequest,
    proofs: Vec<WakeIdentityProof>,
) -> Result<WakeRegistration, WakeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { crate::modules::wake::wake_register(gateway_url, request, proofs).await })
        .await
        .unwrap_or_else(|e| {
            Err(WakeError::RequestFailed {
                reason: format!("Runtime error: {}", e),
            })
        })
}

/// Acknowledge a wake by the id from its envelope.
#[uniffi::export]
pub async fn wake_ack(
    gateway_url: String,
    device_secret: String,
    wake_id: String,
    outcome: WakeAckOutcome,
) -> Result<(), WakeError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        crate::modules::wake::wake_ack(gateway_url, device_secret, wake_id, outcome).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(WakeError::RequestFailed {
            reason: format!("Runtime error: {}", e),
        })
    })
}

/// Mark the app as in use for `ttl_secs` (clamped to 15..=300). Returns the expiry, unix seconds.
#[uniffi::export]
pub async fn wake_set_presence(
    gateway_url: String,
    device_secret: String,
    ttl_secs: u32,
) -> Result<u64, WakeError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        crate::modules::wake::wake_set_presence(gateway_url, device_secret, ttl_secs).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(WakeError::RequestFailed {
            reason: format!("Runtime error: {}", e),
        })
    })
}

/// End presence early.
#[uniffi::export]
pub async fn wake_clear_presence(
    gateway_url: String,
    device_secret: String,
) -> Result<(), WakeError> {
    let rt = ensure_runtime();
    rt.spawn(
        async move { crate::modules::wake::wake_clear_presence(gateway_url, device_secret).await },
    )
    .await
    .unwrap_or_else(|e| {
        Err(WakeError::RequestFailed {
            reason: format!("Runtime error: {}", e),
        })
    })
}

/// Replace the device's topics. Returns the stored topics and the exact names the gateway does not know.
#[uniffi::export]
pub async fn wake_set_topics(
    gateway_url: String,
    device_secret: String,
    topics: Vec<String>,
) -> Result<WakeSubscription, WakeError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        crate::modules::wake::wake_set_topics(gateway_url, device_secret, topics).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(WakeError::RequestFailed {
            reason: format!("Runtime error: {}", e),
        })
    })
}

/// Read the device as the gateway stores it.
#[uniffi::export]
pub async fn wake_get_device(
    gateway_url: String,
    device_secret: String,
) -> Result<WakeDevice, WakeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { crate::modules::wake::wake_get_device(gateway_url, device_secret).await })
        .await
        .unwrap_or_else(|e| {
            Err(WakeError::RequestFailed {
                reason: format!("Runtime error: {}", e),
            })
        })
}

/// Send the gateway's built-in `wake.test` to this device alone. Returns the queued wake's id.
#[uniffi::export]
pub async fn wake_send_test(
    gateway_url: String,
    device_secret: String,
) -> Result<String, WakeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { crate::modules::wake::wake_send_test(gateway_url, device_secret).await })
        .await
        .unwrap_or_else(|e| {
            Err(WakeError::RequestFailed {
                reason: format!("Runtime error: {}", e),
            })
        })
}

/// Unregister the device and revoke its secret.
#[uniffi::export]
pub async fn wake_unregister(gateway_url: String, device_secret: String) -> Result<(), WakeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { crate::modules::wake::wake_unregister(gateway_url, device_secret).await })
        .await
        .unwrap_or_else(|e| {
            Err(WakeError::RequestFailed {
                reason: format!("Runtime error: {}", e),
            })
        })
}

/// List the topics devices can subscribe to.
#[uniffi::export]
pub async fn wake_list_topics(gateway_url: String) -> Result<Vec<WakeTopic>, WakeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { crate::modules::wake::wake_list_topics(gateway_url).await })
        .await
        .unwrap_or_else(|e| {
            Err(WakeError::RequestFailed {
                reason: format!("Runtime error: {}", e),
            })
        })
}

/// Let peers wake `recipient`, an identity this device registered, on the peer
/// `topics` (1 to 16 names). Returns the grant with its `wkg_` token, which the
/// gateway shows only once: hand the token to the peer and keep the grant id to
/// revoke it. `per_hour`, `per_day` and `expires_in_days` default to the
/// gateway's peer settings and are capped at its maximums.
#[uniffi::export]
pub async fn wake_create_grant(
    gateway_url: String,
    device_secret: String,
    recipient: String,
    topics: Vec<String>,
    per_hour: Option<u32>,
    per_day: Option<u32>,
    expires_in_days: Option<u32>,
) -> Result<WakeGrant, WakeError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        crate::modules::wake::wake_create_grant(
            gateway_url,
            device_secret,
            recipient,
            topics,
            per_hour,
            per_day,
            expires_in_days,
        )
        .await
    })
    .await
    .unwrap_or_else(|e| {
        Err(WakeError::RequestFailed {
            reason: format!("Runtime error: {}", e),
        })
    })
}

/// List the grants of this device's identities, live, revoked and expired,
/// oldest first. Never returns tokens.
#[uniffi::export]
pub async fn wake_list_grants(
    gateway_url: String,
    device_secret: String,
) -> Result<Vec<WakeGrantSummary>, WakeError> {
    let rt = ensure_runtime();
    rt.spawn(
        async move { crate::modules::wake::wake_list_grants(gateway_url, device_secret).await },
    )
    .await
    .unwrap_or_else(|e| {
        Err(WakeError::RequestFailed {
            reason: format!("Runtime error: {}", e),
        })
    })
}

/// Revoke a grant by id. Takes effect at once, and repeating it is harmless.
#[uniffi::export]
pub async fn wake_revoke_grant(
    gateway_url: String,
    device_secret: String,
    grant_id: String,
) -> Result<(), WakeError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        crate::modules::wake::wake_revoke_grant(gateway_url, device_secret, grant_id).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(WakeError::RequestFailed {
            reason: format!("Runtime error: {}", e),
        })
    })
}

/// Wake the recipient of a grant a peer handed this app, on a topic the grant
/// covers. The wake is content-free, and every request within the grant's quota
/// gets the same answer whatever became of it. A rejection with code
/// `grant_invalid` means the grant was revoked or expired; `rate_limited` means
/// its quota is used up for now.
#[uniffi::export]
pub async fn wake_send_peer_wake(
    gateway_url: String,
    grant_token: String,
    topic: String,
) -> Result<(), WakeError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        crate::modules::wake::wake_send_peer_wake(gateway_url, grant_token, topic).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(WakeError::RequestFailed {
            reason: format!("Runtime error: {}", e),
        })
    })
}

// ============================================================================
// Trezor Hardware Wallet Functions
// ============================================================================

fn get_trezor_manager() -> &'static TrezorManager {
    TREZOR_MANAGER.get_or_init(TrezorManager::new)
}

// ============================================================================
// Trezor / Bluetooth Functions
// ============================================================================

/// JNI function to initialize btleplug on Android.
/// This is called from Java via BluetoothInit.nativeInit().
///
/// The function name follows JNI naming convention:
/// Java_{package}_{class}_{method} where package dots become underscores
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_to_bitkit_services_BluetoothInit_nativeInit(
    env: jni::JNIEnv,
    _class: jni::objects::JClass,
) -> jni::sys::jboolean {
    use crate::modules::trezor::{is_ble_initialized, set_ble_initialized};

    // Already initialized
    if is_ble_initialized() {
        return jni::sys::JNI_TRUE;
    }

    // Initialize btleplug with the JNI environment
    match btleplug::platform::init(&env) {
        Ok(()) => {
            set_ble_initialized(true);
            jni::sys::JNI_TRUE
        }
        Err(e) => {
            // Log the error - this will be visible in logcat
            log::error!("Failed to initialize btleplug: {:?}", e);
            jni::sys::JNI_FALSE
        }
    }
}

/// Initialize the Trezor manager with optional credential storage.
///
/// The credential_path is used to persist Bluetooth pairing credentials,
/// allowing reconnection without re-pairing.
///
/// NOTE: On Android, you must call the native initBle() function first!
#[uniffi::export]
pub async fn trezor_initialize(credential_path: Option<String>) -> Result<(), TrezorError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().initialize(credential_path).await })
        .await
        .unwrap_or_else(|e| {
            Err(TrezorError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Scan for available Trezor devices (USB + Bluetooth).
///
/// This performs an active Bluetooth scan and enumerates USB devices.
/// Returns a list of discovered devices.
#[uniffi::export]
pub async fn trezor_scan() -> Result<Vec<TrezorDeviceInfo>, TrezorError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().scan().await })
        .await
        .unwrap_or_else(|e| {
            Err(TrezorError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// List previously discovered devices without triggering a new scan.
#[uniffi::export]
pub async fn trezor_list_devices() -> Result<Vec<TrezorDeviceInfo>, TrezorError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().list_devices().await })
        .await
        .unwrap_or_else(|e| {
            Err(TrezorError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Connect to a Trezor device by its ID.
///
/// For Bluetooth devices, this will use stored credentials if available,
/// or trigger pairing if needed.
///
/// `selection` chooses which wallet to open. On THP devices (Safe 5/7) it is
/// bound to the session at creation, so it must be supplied on every connect;
/// there is no separate "set passphrase" step and nothing is cached between
/// calls. Reconnect with a different `selection` to switch wallets.
#[uniffi::export]
pub async fn trezor_connect(
    device_id: String,
    selection: WalletSelection,
) -> Result<TrezorFeatures, TrezorError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().connect(&device_id, selection).await })
        .await
        .unwrap_or_else(|e| {
            Err(TrezorError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Get a Bitcoin address from the connected Trezor device.
#[uniffi::export]
pub async fn trezor_get_address(
    params: TrezorGetAddressParams,
) -> Result<TrezorAddressResponse, TrezorError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().get_address(params).await })
        .await
        .unwrap_or_else(|e| {
            Err(TrezorError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Get a normalized xpub/tpub and display fields from the connected Trezor.
///
/// When importing `response.xpub`, pass the selected BIP-49/BIP-84/BIP-86
/// account type as the onchain `script_type` or `account_type_override`.
/// `displayable_public_key` and Taproot `xpub_segwit` can be descriptors;
/// do not pass them to extended-key import functions.
#[uniffi::export]
pub async fn trezor_get_public_key(
    params: TrezorGetPublicKeyParams,
) -> Result<TrezorPublicKeyResponse, TrezorError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().get_public_key(params).await })
        .await
        .unwrap_or_else(|e| {
            Err(TrezorError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Disconnect from the currently connected Trezor device.
#[uniffi::export]
pub async fn trezor_disconnect() -> Result<(), TrezorError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().disconnect().await })
        .await
        .unwrap_or_else(|e| {
            Err(TrezorError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Check if the Trezor manager is initialized.
#[uniffi::export]
pub async fn trezor_is_initialized() -> bool {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().is_initialized().await })
        .await
        .unwrap_or(false)
}

/// Check if a Trezor device is currently connected.
#[uniffi::export]
pub async fn trezor_is_connected() -> bool {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().is_connected().await })
        .await
        .unwrap_or(false)
}

/// Get information about the currently connected Trezor device.
#[uniffi::export]
pub async fn trezor_get_connected_device() -> Option<TrezorDeviceInfo> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().get_connected_device().await })
        .await
        .unwrap_or(None)
}

/// Get the cached features of the currently connected Trezor device.
///
/// Returns the features that were obtained during `trezor_connect()`, without
/// triggering any device interaction. Returns None if no device is connected.
#[uniffi::export]
pub async fn trezor_get_features() -> Option<TrezorFeatures> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().get_features().await })
        .await
        .unwrap_or(None)
}

/// Refresh features from the currently connected Trezor device.
///
/// This performs a single explicit device request and updates the connected
/// device's cached features. It does not start polling. Returns `NotConnected`
/// if there is no connected device.
#[uniffi::export]
pub async fn trezor_refresh_features() -> Result<TrezorFeatures, TrezorError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().refresh_features().await })
        .await
        .unwrap_or_else(|e| {
            Err(TrezorError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Sign a message with the connected Trezor device.
#[uniffi::export]
pub async fn trezor_sign_message(
    params: TrezorSignMessageParams,
) -> Result<TrezorSignedMessageResponse, TrezorError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().sign_message(params).await })
        .await
        .unwrap_or_else(|e| {
            Err(TrezorError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Verify a message signature with the connected Trezor device.
#[uniffi::export]
pub async fn trezor_verify_message(params: TrezorVerifyMessageParams) -> Result<bool, TrezorError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().verify_message(params).await })
        .await
        .unwrap_or_else(|e| {
            Err(TrezorError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Sign a Bitcoin transaction with the connected Trezor device.
#[uniffi::export]
pub async fn trezor_sign_tx(params: TrezorSignTxParams) -> Result<TrezorSignedTx, TrezorError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().sign_tx(params).await })
        .await
        .unwrap_or_else(|e| {
            Err(TrezorError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Get the device's master root fingerprint as an 8-character hex string.
///
/// Returns the root fingerprint in the standard descriptor format (e.g., "73c5da0a").
/// Requires a connected device.
#[uniffi::export]
pub async fn trezor_get_device_fingerprint() -> Result<String, TrezorError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().get_device_fingerprint().await })
        .await
        .unwrap_or_else(|e| {
            Err(TrezorError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Sign a Bitcoin transaction from a PSBT (base64-encoded).
///
/// Parses the PSBT, extracts inputs/outputs/prev_txs, signs via the connected
/// Trezor device, and returns the signed transaction.
///
/// # Arguments
/// * `psbt_base64` - Base64-encoded PSBT data
/// * `network` - Bitcoin network type. Defaults to Bitcoin (mainnet) if None.
#[uniffi::export]
pub async fn trezor_sign_tx_from_psbt(
    psbt_base64: String,
    network: Option<TrezorCoinType>,
) -> Result<TrezorSignedTx, TrezorError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        get_trezor_manager()
            .sign_tx_from_psbt(psbt_base64, network)
            .await
    })
    .await
    .unwrap_or_else(|e| {
        Err(TrezorError::IoError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

/// Clear stored Bluetooth pairing credentials for a specific Trezor device.
///
/// This removes any stored credentials, requiring re-pairing on the next connection.
/// Useful when a device has been reset or credentials have become stale.
#[uniffi::export]
pub async fn trezor_clear_credentials(device_id: String) -> Result<(), TrezorError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_trezor_manager().clear_credentials(&device_id).await })
        .await
        .unwrap_or_else(|e| {
            Err(TrezorError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

// ============================================================================
// Jade Hardware Wallet Functions
// ============================================================================

fn get_jade_manager() -> &'static JadeManager {
    JADE_MANAGER.get_or_init(JadeManager::new)
}

/// Discover Jade devices.
///
/// Bluetooth discovery is performed by the registered transport callback; on
/// desktop and Python builds, attached USB serial units are enumerated too.
/// Returns `DeviceBusy` while a connection is open, because starting a
/// Bluetooth scan during an active link drops it on Android.
#[uniffi::export]
pub async fn jade_scan(timeout_ms: u32) -> Result<Vec<JadeDeviceInfo>, JadeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_jade_manager().scan(timeout_ms).await })
        .await
        .unwrap_or_else(|e| {
            Err(JadeError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// The devices found by the last scan, without starting a new one.
#[uniffi::export]
pub async fn jade_list_devices() -> Vec<JadeDeviceInfo> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_jade_manager().list_devices().await })
        .await
        .unwrap_or_default()
}

/// Open a device and read its firmware and state summary.
///
/// The path normally comes from the last `jade_scan`, but a known Bluetooth
/// address or serial path can be passed directly to reconnect without a scan.
/// Any previously open connection is closed first. The returned `jade_state`
/// tells the application what to do next: `Locked` means call `jade_unlock`,
/// `Ready` means the device is already usable, and `Uninit` means the user must
/// create or restore a wallet on the device itself.
#[uniffi::export]
pub async fn jade_connect(
    transport: JadeTransportKind,
    path: String,
) -> Result<JadeVersionInfo, JadeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_jade_manager().connect(transport, &path).await })
        .await
        .unwrap_or_else(|e| {
            Err(JadeError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Close the device and clear session state.
///
/// Safe to call while an operation is waiting on a confirmation: the pending
/// request returns `UserCancelled` promptly rather than running out its deadline.
#[uniffi::export]
pub async fn jade_disconnect() -> Result<(), JadeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_jade_manager().disconnect().await })
        .await
        .unwrap_or_else(|e| {
            Err(JadeError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Abort the operation in flight.
///
/// Jade has no cancel message, so this closes the link. The application should
/// reconnect afterwards. This is what backs a cancel button on a signing screen.
///
/// The aborted request returns `UserCancelled`, whether it notices the abort
/// flag or the closed link first, so a cancel never surfaces as a disconnection.
#[uniffi::export]
pub async fn jade_cancel() -> Result<(), JadeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_jade_manager().cancel().await })
        .await
        .unwrap_or_else(|e| {
            Err(JadeError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Tell the library that the native layer saw the device disconnect.
///
/// Without this, an idle Bluetooth drop is invisible until the next request.
/// Await it before reconnecting the same path: a notification that is still
/// pending when a reconnect to that path completes closes the new connection.
#[uniffi::export]
pub async fn jade_notify_disconnected(path: String) {
    let rt = ensure_runtime();
    let _ = rt
        .spawn(async move { get_jade_manager().notify_disconnected(&path).await })
        .await;
}

#[uniffi::export]
pub fn jade_is_connected() -> bool {
    get_jade_manager().is_connected()
}

#[uniffi::export]
pub async fn jade_get_connected_device() -> Option<JadeDeviceInfo> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_jade_manager().connected_device().await })
        .await
        .unwrap_or(None)
}

/// The version summary read at connect or by the last refresh.
///
/// Neither touches the device nor waits for an operation in flight.
#[uniffi::export]
pub async fn jade_get_version_info() -> Option<JadeVersionInfo> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_jade_manager().version_info().await })
        .await
        .unwrap_or(None)
}

/// Re-read the version summary from the device.
#[uniffi::export]
pub async fn jade_refresh_version_info() -> Result<JadeVersionInfo, JadeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_jade_manager().refresh_version_info().await })
        .await
        .unwrap_or_else(|e| {
            Err(JadeError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Check whether the device is idle, busy, or waiting on the user.
#[uniffi::export]
pub async fn jade_ping() -> Result<JadePingStatus, JadeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_jade_manager().ping().await })
        .await
        .unwrap_or_else(|e| {
            Err(JadeError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Unlock the device for a network.
///
/// Runs the blind pinserver exchange when the device asks for it, which needs
/// network access. The PIN is entered on the device and never reaches the host.
#[uniffi::export]
pub async fn jade_unlock(network: JadeNetwork) -> Result<(), JadeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_jade_manager().unlock(network).await })
        .await
        .unwrap_or_else(|e| {
            Err(JadeError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Lock the device and zero its in-memory key material.
#[uniffi::export]
pub async fn jade_logout() -> Result<(), JadeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_jade_manager().logout().await })
        .await
        .unwrap_or_else(|e| {
            Err(JadeError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Fetch an extended public key, echoed back with the path and fingerprint.
#[uniffi::export]
pub async fn jade_get_xpub(
    network: JadeNetwork,
    derivation_path: String,
) -> Result<JadeXpubResponse, JadeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_jade_manager().get_xpub(network, derivation_path).await })
        .await
        .unwrap_or_else(|e| {
            Err(JadeError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// The device's master fingerprint, eight lowercase hex characters.
///
/// This must be supplied as `WalletParams.fingerprint` when composing, or the
/// resulting PSBT carries no BIP32 key origins and the device signs nothing.
#[uniffi::export]
pub async fn jade_get_master_fingerprint(network: JadeNetwork) -> Result<String, JadeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_jade_manager().master_fingerprint(network).await })
        .await
        .unwrap_or_else(|e| {
            Err(JadeError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Fetch the account keys an import needs in one call.
///
/// Shaped like `passport_parse_account_export` so applications have a single
/// import path across signers. Each key is fetched under one held connection,
/// which matters over Bluetooth where every round trip is slow.
#[uniffi::export]
pub async fn jade_get_account_export(
    network: JadeNetwork,
    account_index: u32,
    account_types: Vec<AccountType>,
) -> Result<JadeAccountExport, JadeError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        get_jade_manager()
            .account_export(network, account_index, account_types)
            .await
    })
    .await
    .unwrap_or_else(|e| {
        Err(JadeError::IoError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

/// Display an address on the device and check it against the expected one.
///
/// This always prompts on the device screen, so it is a verification step
/// rather than a way to fetch an address. Returns `AddressMismatch` when the
/// device disagrees with `expected_address`.
#[uniffi::export]
pub async fn jade_verify_address(
    network: JadeNetwork,
    variant: JadeAddressVariant,
    derivation_path: String,
    expected_address: String,
) -> Result<(), JadeError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        get_jade_manager()
            .verify_address(network, variant, derivation_path, expected_address)
            .await
    })
    .await
    .unwrap_or_else(|e| {
        Err(JadeError::IoError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

/// Sign a message, returning the signature with the address that verifies it.
#[uniffi::export]
pub async fn jade_sign_message(
    network: JadeNetwork,
    derivation_path: String,
    message: String,
) -> Result<JadeSignedMessage, JadeError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        get_jade_manager()
            .sign_message(network, derivation_path, message)
            .await
    })
    .await
    .unwrap_or_else(|e| {
        Err(JadeError::IoError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

/// Sign a PSBT, returning the signed PSBT base64 encoded.
///
/// The reply is checked against what was sent before it is returned. Feed the
/// result to `finalize_psbt` with the original PSBT, then broadcast with
/// `onchain_broadcast_raw_tx`.
#[uniffi::export]
pub async fn jade_sign_psbt(network: JadeNetwork, psbt: String) -> Result<String, JadeError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_jade_manager().sign_psbt(network, psbt).await })
        .await
        .unwrap_or_else(|e| {
            Err(JadeError::IoError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Map a generic account type onto Jade's descriptor variant.
#[uniffi::export]
pub fn jade_account_type_to_variant(account_type: AccountType) -> JadeAddressVariant {
    crate::modules::jade::account_type_to_variant(account_type)
}

// ============================================================================
// Account info FFI exports

// ============================================================================

/// Query account information for an extended public key via Electrum.
#[uniffi::export]
pub async fn onchain_get_account_info(
    extended_key: String,
    electrum_url: String,
    network: Option<Network>,
    gap_limit: Option<u32>,
    script_type: Option<AccountType>,
) -> Result<AccountInfoResult, AccountInfoError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        get_account_info(
            &extended_key,
            &electrum_url,
            network,
            gap_limit,
            script_type,
        )
        .await
    })
    .await
    .unwrap_or_else(|e| {
        Err(AccountInfoError::SyncError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

/// Query transaction history and balance for an extended public key via Electrum.
#[uniffi::export]
pub async fn onchain_get_transaction_history(
    extended_key: String,
    electrum_url: String,
    network: Option<Network>,
    script_type: Option<AccountType>,
) -> Result<TransactionHistoryResult, AccountInfoError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        get_transaction_history(&extended_key, &electrum_url, network, script_type).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(AccountInfoError::SyncError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

/// Get full details for a single transaction by txid.
#[uniffi::export]
pub async fn onchain_get_transaction_detail(
    extended_key: String,
    electrum_url: String,
    txid: String,
    network: Option<Network>,
    script_type: Option<AccountType>,
) -> Result<TransactionDetail, AccountInfoError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        get_transaction_detail(&extended_key, &electrum_url, &txid, network, script_type).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(AccountInfoError::SyncError {
            error_details: format!("Runtime error: {}", e),
        })
    })
}

/// Query balance and UTXOs for a single Bitcoin address via Electrum.
#[uniffi::export]
pub async fn onchain_get_address_info(
    address: String,
    electrum_url: String,
    network: Option<Network>,
) -> Result<SingleAddressInfoResult, AccountInfoError> {
    let rt = ensure_runtime();
    rt.spawn(async move { get_address_info(&address, &electrum_url, network).await })
        .await
        .unwrap_or_else(|e| {
            Err(AccountInfoError::SyncError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Convert an account type to its corresponding Trezor script type.
#[uniffi::export]
pub fn trezor_account_type_to_script_type(account_type: AccountType) -> TrezorScriptType {
    account_type_to_script_type(account_type)
}

// ============================================================================
// Compose FFI exports (signer-agnostic)
// ============================================================================

/// Compose a transaction for multiple fee rates, returning one PSBT per rate.
///
/// Creates a BDK wallet from the extended key, syncs via Electrum, then
/// builds PSBTs using BDK's TxBuilder. The PSBTs include BIP32 derivation
/// paths (when fingerprint is provided) and are ready for signing by any
/// PSBT-compatible signer (Trezor, Ledger, software wallet, etc.).
#[uniffi::export]
pub async fn onchain_compose_transaction(params: ComposeParams) -> Vec<ComposeResult> {
    let rt = ensure_runtime();
    let num_rates = params.fee_rates.len();
    rt.spawn(async move { compose_transaction(params).await })
        .await
        .unwrap_or_else(|e| {
            vec![
                ComposeResult::Error {
                    error: format!("Runtime error: {}", e),
                };
                num_rates
            ]
        })
}

/// Broadcast a signed raw transaction via Electrum.
///
/// Takes a hex-encoded serialized transaction and an Electrum server URL.
/// Returns the transaction ID on success.
#[uniffi::export]
pub async fn onchain_broadcast_raw_tx(
    serialized_tx: String,
    electrum_url: String,
) -> Result<String, BroadcastError> {
    let rt = ensure_runtime();
    rt.spawn(async move { broadcast_raw_tx(serialized_tx, &electrum_url).await })
        .await
        .unwrap_or_else(|e| {
            Err(BroadcastError::TaskError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

// ============================================================================
// Onchain xpub watcher
// ============================================================================

/// Start monitoring an xpub for transaction activity via Electrum subscriptions.
///
/// Each watcher receives its own listener — no global registration needed.
#[uniffi::export]
pub async fn onchain_start_watcher(
    params: WatcherParams,
    listener: Arc<dyn EventListener>,
) -> Result<(), AccountInfoError> {
    let rt = ensure_runtime();
    rt.spawn(async move { start_watcher(params, listener).await })
        .await
        .unwrap_or_else(|e| {
            Err(AccountInfoError::WatcherError {
                error_details: format!("Runtime error: {}", e),
            })
        })
}

/// Stop a specific xpub watcher by ID.
#[uniffi::export]
pub fn onchain_stop_watcher(watcher_id: String) -> Result<(), AccountInfoError> {
    stop_watcher(&watcher_id)
}

/// Stop all active xpub watchers.
#[uniffi::export]
pub fn onchain_stop_all_watchers() {
    stop_all_watchers();
}

// ============================================================================
// Pubky Swaps as Paykit routes
// ============================================================================

fn pubky_swaps_runtime_err(e: tokio::task::JoinError) -> PubkySwapError {
    PubkySwapError::Transport {
        error_details: format!("Runtime error: {}", e),
    }
}

/// The `swap/1` edges a Pubky Swaps provider advertises right now, read from its live offer
/// over iroh. The wallet's swap identity is derived from `mnemonic`.
#[uniffi::export]
pub async fn pubky_swaps_provider_edges(
    provider_pubky: String,
    mnemonic: String,
    bip39_passphrase: Option<String>,
) -> Result<Vec<SwapRouteEdge>, PubkySwapError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        pubky_swaps::provider_edges(provider_pubky, mnemonic, bip39_passphrase).await
    })
    .await
    .unwrap_or_else(|e| Err(pubky_swaps_runtime_err(e)))
}

/// Pick how to pay a Paykit contact. Returns `Direct` when a balance the wallet holds reaches
/// one of the contact's endpoints, otherwise the cheaper of the request's service legs and the
/// trusted Pubky Swaps providers' firm quotes, or `None` with a reason. The user never picks
/// the route.
///
/// Each candidate in `request.providers`, at most 30, is asked for its offer over iroh. iroh finds
/// a candidate's address through n0's discovery servers, so n0 sees the keys looked up from the
/// wallet's swap identity and IP: pass candidates the user expects to route through, not every
/// contact, where that matters.
#[uniffi::export]
pub async fn pubky_swaps_route_paykit_payment(
    request: PaykitRouteRequest,
    network: Network,
    mnemonic: String,
    bip39_passphrase: Option<String>,
) -> Result<PaykitRoute, PubkySwapError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        pubky_swaps::route_paykit_payment(request, network.into(), mnemonic, bip39_passphrase).await
    })
    .await
    .unwrap_or_else(|e| Err(pubky_swaps_runtime_err(e)))
}

/// Commit to a routed quote and get the hold invoice to pay. The provider's contract and invoice
/// are checked against the quote and the wallet's own keys before they are returned.
#[uniffi::export]
pub async fn pubky_swaps_commit_route(
    quote_id: String,
    electrum_url: String,
    mnemonic: String,
    bip39_passphrase: Option<String>,
) -> Result<PubkySwapRoutePayment, PubkySwapError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        pubky_swaps::commit_route(quote_id, electrum_url, mnemonic, bip39_passphrase).await
    })
    .await
    .unwrap_or_else(|e| Err(pubky_swaps_runtime_err(e)))
}

/// Advance a committed route: once the provider's lockup has its confirmations, claim it to the
/// contact's address. Call after paying the hold invoice, until it reports `Claimed`.
#[uniffi::export]
pub async fn pubky_swaps_advance(
    swap_id: String,
    mnemonic: String,
    bip39_passphrase: Option<String>,
) -> Result<PubkySwapRouteStatus, PubkySwapError> {
    let rt = ensure_runtime();
    rt.spawn(async move { pubky_swaps::advance_swap(swap_id, mnemonic, bip39_passphrase).await })
        .await
        .unwrap_or_else(|e| Err(pubky_swaps_runtime_err(e)))
}

/// Hand a committed swap's provider a wake grant, so it wakes this device once the swap can be
/// claimed. Only for a swap whose commit reported `provider_takes_wake`. Create the grant with
/// `wake_create_grant` on `swap.claimable`, expiring after the claim window, and revoke it when
/// the swap ends. Sending the same grant again is accepted; a different one for the same swap is
/// refused. Returns whether the provider already sees the swap as claimable: then no wake comes,
/// so advance it now. That is a hint only: `pubky_swaps_advance` checks the lockup itself. The
/// token never appears in the swap record, logs or errors.
#[uniffi::export]
pub async fn pubky_swaps_send_wake_capability(
    swap_id: String,
    gateway_url: String,
    token: String,
    expires_at: u64,
    mnemonic: String,
    bip39_passphrase: Option<String>,
) -> Result<bool, PubkySwapError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        pubky_swaps::send_wake_capability(
            swap_id,
            gateway_url,
            token,
            expires_at,
            mnemonic,
            bip39_passphrase,
        )
        .await
    })
    .await
    .unwrap_or_else(|e| Err(pubky_swaps_runtime_err(e)))
}

/// Rebuild the swaps this wallet started, for a wallet restored from its seed. Each of
/// `providers` that supports it lists the swaps it holds for the wallet's swap identity, and the
/// wallet derives their keys from the seed and checks them against each contract. A swap gets a
/// record only when `sent_payments`, the Lightning payments the wallet's node sent and whether
/// each settled, holds its hash for no more than its lockup plus the most fees the wallet accepts. The contact's address is not
/// in the listing, so a restored swap claims to `payout_address`, the wallet's own. Drive each
/// restored and known swap with `pubky_swaps_advance`; restore again for an incomplete provider.
#[uniffi::export]
#[allow(clippy::too_many_arguments)]
pub async fn pubky_swaps_restore(
    providers: Vec<String>,
    sent_payments: Vec<PubkySwapSentPayment>,
    electrum_url: String,
    payout_address: String,
    fee_rate_sat_vb: u64,
    network: Network,
    mnemonic: String,
    bip39_passphrase: Option<String>,
) -> Result<PubkySwapRestoreReport, PubkySwapError> {
    let rt = ensure_runtime();
    rt.spawn(async move {
        pubky_swaps::restore_swaps(
            providers,
            sent_payments,
            electrum_url,
            payout_address,
            fee_rate_sat_vb,
            network.into(),
            mnemonic,
            bip39_passphrase,
        )
        .await
    })
    .await
    .unwrap_or_else(|e| Err(pubky_swaps_runtime_err(e)))
}

/// Split a contact's endpoints into those the Paykit router can pay on `network` and those it
/// skips, with why: an identifier it doesn't know, an on-chain identifier for another network, or
/// no value. Both apps use it so neither drops an endpoint silently, and the router applies the
/// same filter.
#[uniffi::export]
pub fn paykit_route_filter_endpoints(
    endpoints: Vec<PaykitEndpoint>,
    network: Network,
) -> PaykitEndpointFilter {
    modules::paykit_route::filter_endpoints(&endpoints, network.into())
}

/// Pick how to pay a Paykit contact: `Direct` when a balance of the amount's asset reaches one of
/// the contact's endpoints, otherwise the cheapest of the request's service legs, or `None` with a
/// reason. The user never picks the route.
#[uniffi::export]
pub fn paykit_route_payment(
    request: PaykitRouteRequest,
    network: Network,
) -> Result<PaykitRoute, PaykitRouteError> {
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    modules::paykit_route::route_payment(&request, network.into(), now_unix)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drives the exported entry points through the global database, so a
    /// wrapper that dropped `wallet_id` or fell back to an unscoped getter
    /// would fail here even while the `ActivityDB` tests pass.
    #[test]
    fn test_exported_scoped_getters_preserve_wallet_id() {
        let base_path =
            std::env::temp_dir().join(format!("bitkitcore_lib_test_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&base_path).unwrap();
        init_db(base_path.to_string_lossy().into_owned()).unwrap();

        let hardware_wallet_id = format!("trezor:{}", "c".repeat(64));

        let mut activity = OnchainActivity {
            wallet_id: DEFAULT_WALLET_ID.to_string(),
            id: "main_activity".to_string(),
            tx_type: PaymentType::Sent,
            tx_id: "main_txid".to_string(),
            value: 50000,
            fee: 500,
            fee_rate: 1,
            address: "bc1q...".to_string(),
            confirmed: true,
            timestamp: 1234567890,
            is_boosted: false,
            boost_tx_ids: vec![],
            is_transfer: false,
            does_exist: true,
            confirm_timestamp: Some(1234568890),
            channel_id: None,
            transfer_tx_id: None,
            contact: None,
            created_at: None,
            updated_at: None,
            seen_at: None,
        };
        insert_activity(Activity::Onchain(activity.clone())).unwrap();
        activity.wallet_id = hardware_wallet_id.clone();
        activity.id = "hardware_activity".to_string();
        activity.tx_id = "hardware_txid".to_string();
        insert_activity(Activity::Onchain(activity)).unwrap();

        upsert_tags(vec![
            ActivityTags {
                wallet_id: DEFAULT_WALLET_ID.to_string(),
                activity_id: "main_activity".to_string(),
                tags: vec!["main".to_string()],
            },
            ActivityTags {
                wallet_id: hardware_wallet_id.clone(),
                activity_id: "hardware_activity".to_string(),
                tags: vec!["hardware".to_string()],
            },
        ])
        .unwrap();

        let default_tags = get_activities_tags(Some(DEFAULT_WALLET_ID.to_string())).unwrap();
        assert_eq!(default_tags.len(), 1);
        assert_eq!(default_tags[0].wallet_id, DEFAULT_WALLET_ID);
        assert_eq!(default_tags[0].tags, vec!["main".to_string()]);

        let hardware_tags = get_activities_tags(Some(hardware_wallet_id.clone())).unwrap();
        assert_eq!(hardware_tags.len(), 1);
        assert_eq!(hardware_tags[0].wallet_id, hardware_wallet_id);
        assert_eq!(hardware_tags[0].tags, vec!["hardware".to_string()]);

        let tag_scopes = |tags: &[ActivityTags]| {
            tags.iter()
                .map(|entry| (entry.wallet_id.clone(), entry.activity_id.clone()))
                .collect::<Vec<_>>()
        };
        let all_tags = get_activities_tags(None).unwrap();
        assert_eq!(all_tags.len(), 2);
        assert_eq!(
            tag_scopes(&all_tags),
            tag_scopes(&get_all_activities_tags().unwrap())
        );

        let mut hardware_metadata = PreActivityMetadata {
            wallet_id: DEFAULT_WALLET_ID.to_string(),
            payment_id: "bc1qmain".to_string(),
            tags: vec!["main".to_string()],
            payment_hash: None,
            tx_id: None,
            address: None,
            is_receive: false,
            fee_rate: 0,
            is_transfer: false,
            channel_id: None,
            created_at: 0,
        };
        add_pre_activity_metadata(hardware_metadata.clone()).unwrap();
        hardware_metadata.wallet_id = hardware_wallet_id.clone();
        hardware_metadata.payment_id = "bc1qhardware".to_string();
        hardware_metadata.tags = vec!["hardware".to_string()];
        add_pre_activity_metadata(hardware_metadata).unwrap();

        let default_metadata =
            get_pre_activity_metadata_list(Some(DEFAULT_WALLET_ID.to_string())).unwrap();
        assert_eq!(default_metadata.len(), 1);
        assert_eq!(default_metadata[0].wallet_id, DEFAULT_WALLET_ID);
        assert_eq!(default_metadata[0].payment_id, "bc1qmain");

        let hardware_metadata =
            get_pre_activity_metadata_list(Some(hardware_wallet_id.clone())).unwrap();
        assert_eq!(hardware_metadata.len(), 1);
        assert_eq!(hardware_metadata[0].wallet_id, hardware_wallet_id);
        assert_eq!(hardware_metadata[0].payment_id, "bc1qhardware");

        let metadata_scopes = |metadata: &[PreActivityMetadata]| {
            metadata
                .iter()
                .map(|entry| (entry.wallet_id.clone(), entry.payment_id.clone()))
                .collect::<Vec<_>>()
        };
        let all_metadata = get_pre_activity_metadata_list(None).unwrap();
        assert_eq!(all_metadata.len(), 2);
        assert_eq!(
            metadata_scopes(&all_metadata),
            metadata_scopes(&get_all_pre_activity_metadata().unwrap())
        );

        assert!(get_activities_tags(Some("ledger:unknown".to_string()))
            .unwrap()
            .is_empty());
        assert!(
            get_pre_activity_metadata_list(Some("ledger:unknown".to_string()))
                .unwrap()
                .is_empty()
        );

        std::fs::remove_dir_all(&base_path).ok();
    }
}

#[cfg(test)]
mod read_pubky_tests {
    use super::read_pubky;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn a_dropped_read_stops() {
        let steps = Arc::new(AtomicUsize::new(0));
        let counted = steps.clone();
        let read = read_pubky(async move {
            loop {
                counted.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            #[allow(unreachable_code)]
            Ok::<(), crate::PubkyError>(())
        });
        // The caller gives up on the read.
        let _ = tokio::time::timeout(Duration::from_millis(50), read).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let after_drop = steps.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(steps.load(Ordering::SeqCst), after_drop);
    }
}
