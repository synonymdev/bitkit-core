use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use bdk_chain::spk_client::{FullScanRequest, SyncRequest};
use bdk_chain::ChainPosition;
use bdk_wallet::{
    KeychainKind, LoadError, LoadMismatch, LoadWithPersistError, PersistedWallet, Update, Wallet,
};
use bdk_wallet_aggregate::AggregateWallet;
use bitcoin::{Address, Network, Transaction, Txid};

use super::descriptors::{account_descriptors, derive_account_xpub_string, Seed};
use super::electrum::{
    connect_electrum, needs_reconnect, validate_server_url, ChainSource, Connector,
    DEFAULT_STOP_GAP, MAX_STOP_GAP,
};
use super::errors::OnchainWalletError;
use super::persister::AccountPersister;
use super::store::{AccountRow, SideWrite, Store};
use super::types::{
    OnchainAccountSyncResult, OnchainAddressInfo, OnchainAddressType, OnchainAddressTypeBalance,
    OnchainKeychainKind, OnchainSyncKind, OnchainSyncResult, OnchainWalletAccount,
    OnchainWalletAccountConfig, OnchainWalletBalance, OnchainWalletConfig, OnchainWalletStatus,
    OnchainWalletTransaction, OnchainWalletUtxo, MAX_ONCHAIN_WALLET_ACCOUNT_INDEX,
};
use crate::ffi_guard::{catch_panic, lock_or_recover, run_blocking, run_on_runtime};
use crate::onchain::Network as CoreNetwork;

mod build;
mod coins;
mod rivals;
mod select;
mod send;

/// The pure fee functions, for the tests.
#[cfg(test)]
pub(super) mod send_for_test {
    pub(in super::super) use super::send::{
        cpfp_child_rate, left_to_lift, rate_from_btc_per_kvb, Ancestor, VerifyForTest,
        MAX_FEE_RATE_SAT_PER_KWU, MAX_LOOKUPS_PER_SYNC, MIN_FEE_RATE_SAT_PER_KWU,
    };
}

pub use send::PreparedOnchainSend;

type Aggregate = AggregateWallet<OnchainWalletAccount, AccountPersister>;
type AccountWallet = PersistedWallet<AccountPersister>;

/// Scripts past the last revealed one that an account at index 1 or above keeps watching.
/// ldk-node uses its full-scan stop gap for this.
const DERIVED_ACCOUNT_LOOKAHEAD: u32 = DEFAULT_STOP_GAP;
/// The highest non-hardened BIP 32 child index.
const MAX_DERIVATION_INDEX: u32 = (1 << 31) - 1;
/// Scripts per keychain, past the last revealed one, that a full scan asks the server about
/// before it gives up. A scan ends after `stop_gap` unused scripts in a row, so only a wallet
/// with this many used addresses it never revealed, or a server that reports a payment at
/// every script, gets here.
const MAX_FULL_SCAN_SCRIPTS: u32 = 100_000;
/// How far past the last revealed index one `reveal_receive_addresses_to*` call may go. Each
/// revealed address is derived here, on every later open, and asked about in every sync.
pub(super) const MAX_REVEAL_AHEAD: u32 = 10_000;
/// The outputs of all transactions the loaded accounts know may add up to this much. BDK and
/// rust-bitcoin add amounts with arithmetic that panics on overflow, within an account and,
/// for the balance, across accounts; below this bound no sum of them can overflow 64 bits.
/// It is 1,000 times all bitcoin, so no real history is near it.
const MAX_WALLET_OUTPUT_SATS: u128 = 1_000 * 21_000_000 * 100_000_000;

/// Runs `task` on the blocking pool of the crate's own Tokio runtime. A panic in it, or a
/// runtime that cannot start, is an `Internal` error.
///
/// The future needs no Tokio runtime where it is polled. Kotlin and Swift poll an exported
/// future on their own threads, where a bare `spawn_blocking` panics unless the export names
/// Tokio as its runtime; this does not depend on that attribute.
async fn blocking<T: Send + 'static>(
    name: &'static str,
    task: impl FnOnce() -> Result<T, OnchainWalletError> + Send + 'static,
) -> Result<T, OnchainWalletError> {
    run_on_runtime(
        run_blocking(name, task, OnchainWalletError::internal),
        OnchainWalletError::internal,
    )
    .await
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// What the wallet tracks per loaded account besides its BDK wallet.
#[derive(Debug, Clone, Copy)]
struct AccountMeta {
    /// Changes when the account is unloaded and loaded again, so a sync that started on the
    /// old wallet is not applied to the new one.
    instance: u64,
    /// False until a full scan of the account was stored. Such an account is full scanned by
    /// the next sync.
    full_scanned: bool,
    last_sync_at: Option<u64>,
}

struct WalletState {
    /// The accounts that are loaded: the ones the app sees, and hidden ones.
    ///
    /// An account the app took away, or opened the wallet without, stays loaded while a
    /// stored broadcast spends from it or pays it ([`send::SendBook::needs`]): it is
    /// synced and its broadcasts are settled, sent again and bumped like any other. It is
    /// hidden: balances, coins, addresses and transaction lists leave it out. It is
    /// unloaded when the last such broadcast is gone.
    aggregate: Aggregate,
    primary: OnchainAddressType,
    monitored: Vec<OnchainAddressType>,
    derived_accounts: Vec<OnchainWalletAccount>,
    meta: HashMap<OnchainWalletAccount, AccountMeta>,
    next_instance: u64,
    /// Counts what changes the scripts a sync asks about: a revealed address, an account
    /// loaded or unloaded. A sync that took its requests at another count did not cover the
    /// wallet as it is now.
    changes: u64,
    store: Arc<Store>,
    /// Prepared sends, the coins they hold, and the stored broadcasts.
    sends: send::SendBook,
}

struct ServerState {
    url: String,
    /// Changes with the URL, so a sync that started on the old server is not applied.
    generation: u64,
    source: Option<Arc<dyn ChainSource>>,
}

enum SyncMode {
    /// Incremental, except for accounts that were never full scanned.
    Auto,
    FullScan {
        stop_gap: u32,
    },
}

enum AccountRequest {
    FullScan(FullScanRequest<KeychainKind>),
    Incremental(SyncRequest<(KeychainKind, u32)>),
}

struct PlannedSync {
    account: OnchainWalletAccount,
    instance: u64,
    request: AccountRequest,
    /// Set when a full scan asked for more scripts than a wallet can have.
    scan_limit_hit: Arc<AtomicBool>,
}

struct SyncPlan {
    accounts: Vec<PlannedSync>,
    /// The wallet's transactions, which the server need not send again.
    cached_txs: Vec<Arc<Transaction>>,
    /// `WalletState::changes` when the requests were taken.
    changes: u64,
    /// The transactions this wallet broadcast, as they were when the requests were taken.
    tracked: HashMap<Txid, send::Tracked>,
    /// The tracked transactions the wallets did not count then. The server is asked about
    /// each, because the wallets' requests never report them as missing.
    uncounted: Vec<Txid>,
}

/// The last finished sync, for calls that waited for it.
struct FinishedSync {
    sequence: u64,
    server_generation: u64,
    /// `WalletState::changes` when the sync took its requests.
    planned_changes: u64,
    result: OnchainSyncResult,
}

/// What ends a running sync early. Read without a lock, also from inside a scan.
struct SyncSignals {
    stopped: AtomicBool,
    /// Mirrors `ServerState::generation`.
    server_generation: AtomicU64,
}

/// One sync's view of [`SyncSignals`]: still wanted while the wallet runs and the server is
/// the one the sync started with.
#[derive(Clone)]
struct SyncWanted {
    signals: Arc<SyncSignals>,
    server_generation: u64,
}

impl SyncWanted {
    fn check(&self) -> Result<(), OnchainWalletError> {
        if self.signals.stopped.load(Ordering::Acquire) {
            return Err(OnchainWalletError::WalletStopped);
        }
        if self.signals.server_generation.load(Ordering::Acquire) != self.server_generation {
            return Err(OnchainWalletError::SyncSuperseded);
        }
        Ok(())
    }
}

/// The scripts of one keychain for a full scan. bdk_electrum asks for them one by one and
/// stops when this ends, so ending it is how a scan is cut short between two requests: when
/// the sync is no longer wanted, or when the server has reported payments at more scripts
/// than any wallet has, which would otherwise keep the scan going for ever.
struct ScanScripts<I> {
    scripts: I,
    handed_out: u32,
    limit: u32,
    limit_hit: Arc<AtomicBool>,
    wanted: SyncWanted,
}

impl<I: Iterator<Item = (u32, bitcoin::ScriptBuf)>> Iterator for ScanScripts<I> {
    type Item = (u32, bitcoin::ScriptBuf);

    fn next(&mut self) -> Option<Self::Item> {
        if self.wanted.check().is_err() {
            return None;
        }
        if self.handed_out >= self.limit {
            self.limit_hit.store(true, Ordering::Release);
            return None;
        }
        self.handed_out += 1;
        self.scripts.next()
    }
}

/// An on-chain wallet on `bdk_wallet`, stored in one SQLite file.
///
/// Locks: `state` guards the wallets and is only held for in-memory work and short store
/// writes, never across a network call. A sync plans under it, talks to the server without
/// it, and takes it again to apply the result. `sync_gate` lets one sync run at a time.
/// A send builds and signs under it, and broadcasts without it.
/// Lock order is `sync_gate`, `last_sync`, `state`, `server`, then the store's connection.
/// `last_sync` is only taken by the sync that holds `sync_gate`. A prepared send's own status
/// lock comes before `state`.
#[derive(uniffi::Object)]
pub struct OnchainWallet {
    network: Network,
    seed: Seed,
    include_untrusted_pending_in_spendable: bool,
    /// `None` once the wallet is stopped.
    state: Mutex<Option<WalletState>>,
    server: Mutex<ServerState>,
    connector: Connector,
    sync_gate: Arc<tokio::sync::Mutex<()>>,
    finished_syncs: AtomicU64,
    last_sync: Mutex<Option<FinishedSync>>,
    signals: Arc<SyncSignals>,
    /// Scripts per keychain, past the last revealed one, a full scan may ask the server about.
    full_scan_script_limit: AtomicU32,
    /// Seconds a prepared send holds its coins.
    prepared_ttl_secs: AtomicU64,
    /// Seconds after a broadcast in which a sync does not drop the transaction.
    eviction_grace_secs: AtomicU64,
    /// How many syncs must miss a tracked transaction before it is dropped, the second
    /// one a minute after the first: see `lost_twice`.
    misses_before_drop: AtomicU32,
    unknown_dismiss_age_secs: AtomicU64,
    /// Prepared sends whose objects were freed, until a call forgets them.
    freed_sends: Mutex<Vec<u64>>,
    /// Counts syncs that asked the server about tracked transactions, so that each sync
    /// starts where the one before stopped.
    lookup_turn: AtomicU64,
    #[cfg(test)]
    panic_in_dispatch: AtomicBool,
    /// Where tests put the change, `u64::MAX` for anywhere.
    #[cfg(test)]
    change_place_for_test: AtomicU64,
}

fn map_load_error(error: LoadWithPersistError<OnchainWalletError>) -> OnchainWalletError {
    // These errors can print descriptors, so only their kind is kept.
    match error {
        LoadWithPersistError::Persist(error) => error,
        LoadWithPersistError::InvalidChangeSet(LoadError::Mismatch(mismatch)) => match mismatch {
            LoadMismatch::Network { .. } | LoadMismatch::Genesis { .. } => {
                OnchainWalletError::NetworkMismatch
            }
            LoadMismatch::Descriptor { .. } => OnchainWalletError::SeedMismatch,
        },
        LoadWithPersistError::InvalidChangeSet(LoadError::Descriptor(_)) => {
            OnchainWalletError::internal("descriptor was refused on load")
        }
        LoadWithPersistError::InvalidChangeSet(LoadError::MissingNetwork) => {
            OnchainWalletError::corrupt("stored wallet has no network")
        }
        LoadWithPersistError::InvalidChangeSet(LoadError::MissingGenesis) => {
            OnchainWalletError::corrupt("stored wallet has no genesis block")
        }
        LoadWithPersistError::InvalidChangeSet(LoadError::MissingDescriptor(_)) => {
            OnchainWalletError::corrupt("stored wallet has no descriptor")
        }
    }
}

/// Loads the account's wallet from the store, or creates it. No network call.
fn open_account(
    store: &Arc<Store>,
    seed: &Seed,
    network: Network,
    account: OnchainWalletAccount,
) -> Result<(AccountWallet, AccountPersister, AccountRow, bool), OnchainWalletError> {
    let row = store.ensure_account(account)?;
    let mut persister = AccountPersister::new(Arc::clone(store), row.id);
    let (external, internal) = account_descriptors(seed, network, account)?;
    let lookahead = (account.account_index != 0).then_some(DERIVED_ACCOUNT_LOOKAHEAD);

    let mut load = Wallet::load()
        .descriptor(KeychainKind::External, Some(external.clone()))
        .descriptor(KeychainKind::Internal, Some(internal.clone()))
        .extract_keys()
        .check_network(network);
    if let Some(lookahead) = lookahead {
        load = load.lookahead(lookahead);
    }
    // BDK builds the wallet from stored data, so a panic there means the data is bad.
    let loaded = catch_panic(
        || load.load_wallet(&mut persister).map_err(map_load_error),
        |_| OnchainWalletError::corrupt("stored wallet could not be rebuilt"),
    )?;
    if let Some(wallet) = loaded {
        return Ok((wallet, persister, row, false));
    }

    let mut create = Wallet::create(external, internal).network(network);
    if let Some(lookahead) = lookahead {
        create = create.lookahead(lookahead);
    }
    let wallet = create.create_wallet(&mut persister).map_err(|error| {
        use bdk_wallet::CreateWithPersistError;
        match error {
            CreateWithPersistError::Persist(error) => error,
            CreateWithPersistError::DataAlreadyExists(_) => {
                OnchainWalletError::corrupt("stored wallet changed while it was created")
            }
            CreateWithPersistError::Descriptor(_) => {
                OnchainWalletError::internal("descriptor was refused on create")
            }
        }
    })?;
    // A new account has no full scan yet, whatever an older row said.
    Ok((wallet, persister, row, true))
}

fn address_info(info: bdk_wallet::AddressInfo) -> OnchainAddressInfo {
    OnchainAddressInfo {
        index: info.index,
        address: info.address.to_string(),
        keychain: info.keychain.into(),
    }
}

/// Refuses an update with an amount no real transaction can carry. A server can put any
/// transaction in an update, and BDK adds amounts with arithmetic that panics on overflow.
fn validate_update(update: &Update) -> Result<(), OnchainWalletError> {
    let max = bitcoin::Amount::MAX_MONEY.to_sat();
    let invalid = || OnchainWalletError::SyncFailed {
        reason: "the server sent a transaction with an impossible amount".into(),
    };
    for tx in &update.tx_update.txs {
        let mut total = 0u64;
        for output in &tx.output {
            total = total
                .checked_add(output.value.to_sat())
                .filter(|total| *total <= max)
                .ok_or_else(invalid)?;
        }
    }
    if update
        .tx_update
        .txouts
        .values()
        .any(|output| output.value.to_sat() > max)
    {
        return Err(invalid());
    }
    Ok(())
}

/// The fee of `tx`, when every output it spends is known to some account: the server sends
/// them with the wallet's transactions. `None` for a coinbase or an unknown input.
fn transaction_fee(aggregate: &Aggregate, tx: &Transaction) -> Option<u64> {
    if tx.is_coinbase() {
        return None;
    }
    let mut inputs = 0u64;
    for input in &tx.input {
        let value = aggregate
            .wallets()
            .values()
            .find_map(|wallet| wallet.tx_graph().get_txout(input.previous_output))?
            .value;
        inputs = inputs.checked_add(value.to_sat())?;
    }
    let mut outputs = 0u64;
    for output in &tx.output {
        outputs = outputs.checked_add(output.value.to_sat())?;
    }
    inputs.checked_sub(outputs)
}

/// An incremental sync request: every revealed script of both keychains, and the scripts the
/// wallet keeps derived past the last revealed one (BDK's lookahead, 25 for account 0).
///
/// The scripts ahead matter after a restore. The first full scan reveals up to the last
/// *used* address, but the wallet this store replaces may have handed out later ones. A
/// payment to one of those is found here, and applying it reveals up to it.
fn incremental_request(wallet: &AccountWallet) -> SyncRequest<(KeychainKind, u32)> {
    let index = wallet.spk_index();
    let lookahead = index.lookahead();
    let mut ahead = Vec::new();
    for keychain in [KeychainKind::External, KeychainKind::Internal] {
        let start = match wallet.derivation_index(keychain) {
            Some(last) => match last.checked_add(1) {
                Some(next) => next,
                None => continue,
            },
            None => 0,
        };
        for derivation_index in (start..=MAX_DERIVATION_INDEX).take(lookahead as usize) {
            // A script past the derived range is left out, not derived here.
            if let Some(spk) = index.spk_at_index(keychain, derivation_index) {
                ahead.push(((keychain, derivation_index), spk));
            }
        }
    }
    wallet
        .start_sync_with_revealed_spks()
        .spks_with_indexes(ahead)
        .build()
}

/// What the outputs of every transaction an account knows add up to.
fn output_total(wallet: &AccountWallet) -> u128 {
    let graph = wallet.tx_graph();
    let sats = |output: &bitcoin::TxOut| u128::from(output.value.to_sat());
    let in_txs: u128 = graph
        .full_txs()
        .map(|tx| tx.output.iter().map(sats).sum::<u128>())
        .sum();
    let floating: u128 = graph
        .floating_txouts()
        .map(|(_, output)| sats(output))
        .sum();
    in_txs + floating
}

/// The error for stored accounts that are over [`MAX_WALLET_OUTPUT_SATS`] together. Each was
/// under it when it was synced, with the others not loaded. Only a server that made
/// transactions up gets a store there, so the answer is the one for a corrupt store: delete
/// it and scan again.
fn output_total_exceeded() -> OnchainWalletError {
    OnchainWalletError::corrupt("the stored transactions are worth more than all bitcoin")
}

/// Refuses an update that would take the loaded accounts' outputs past
/// [`MAX_WALLET_OUTPUT_SATS`]. Each output of an update is possible on its own (see
/// [`validate_update`]); a server can still send thousands of them, and their sum would
/// overflow in a later balance or fee.
fn check_output_total(
    aggregate: &Aggregate,
    account: OnchainWalletAccount,
    update: &Update,
) -> Result<(), OnchainWalletError> {
    let wallet = aggregate
        .wallet(&account)
        .ok_or(OnchainWalletError::AccountNotRegistered)?;
    let graph = wallet.tx_graph();
    let sats = |output: &bitcoin::TxOut| u128::from(output.value.to_sat());
    let mut total: u128 = aggregate.wallets().values().map(output_total).sum();
    for tx in &update.tx_update.txs {
        if graph.get_tx(tx.compute_txid()).is_none() {
            total += tx.output.iter().map(sats).sum::<u128>();
        }
    }
    total += update.tx_update.txouts.values().map(sats).sum::<u128>();
    if total > MAX_WALLET_OUTPUT_SATS {
        return Err(OnchainWalletError::SyncFailed {
            reason: "the server sent transactions worth more than all bitcoin".into(),
        });
    }
    Ok(())
}

fn validate_account_index(account_index: u32) -> Result<(), OnchainWalletError> {
    if account_index == 0 || account_index > MAX_ONCHAIN_WALLET_ACCOUNT_INDEX {
        return Err(OnchainWalletError::InvalidIndex);
    }
    Ok(())
}

impl WalletState {
    fn register(&mut self, account: OnchainWalletAccount, row: AccountRow, created: bool) {
        let instance = self.next_instance;
        self.next_instance += 1;
        self.changes += 1;
        self.meta.insert(
            account,
            AccountMeta {
                instance,
                full_scanned: !created && row.last_full_scan_at.is_some(),
                last_sync_at: if created { None } else { row.last_sync_at },
            },
        );
    }

    fn loaded_accounts(&self) -> Vec<OnchainWalletAccount> {
        let mut accounts = self.aggregate.loaded_keys();
        accounts.sort();
        accounts
    }

    fn primary_account(&self) -> OnchainWalletAccount {
        OnchainWalletAccount::account_zero(self.primary)
    }

    /// Whether the app sees `account`: the primary one, a monitored type, or a derived
    /// account.
    fn shown(&self, account: &OnchainWalletAccount) -> bool {
        *account == self.primary_account()
            || self.derived_accounts.contains(account)
            || self
                .monitored
                .iter()
                .any(|monitored| OnchainWalletAccount::account_zero(*monitored) == *account)
    }

    fn shown_accounts(&self) -> Vec<OnchainWalletAccount> {
        let mut accounts = self.loaded_accounts();
        accounts.retain(|account| self.shown(account));
        accounts
    }

    /// The wallet of `account` when the app sees it.
    fn shown_wallet(
        &self,
        account: &OnchainWalletAccount,
    ) -> Result<&AccountWallet, OnchainWalletError> {
        self.aggregate
            .wallet(account)
            .filter(|_| self.shown(account))
            .ok_or(OnchainWalletError::AccountNotRegistered)
    }
}

impl OnchainWallet {
    pub(super) fn open_with_seed(
        seed: Seed,
        network: Network,
        config: OnchainWalletConfig,
        electrum_url: String,
        storage_path: String,
        connector: Connector,
    ) -> Result<Self, OnchainWalletError> {
        let url = validate_server_url(&electrum_url)?;

        let mut monitored = Vec::new();
        for address_type in &config.address_types_to_monitor {
            if *address_type != config.address_type && !monitored.contains(address_type) {
                monitored.push(*address_type);
            }
        }
        let mut derived_accounts = Vec::new();
        for account in &config.onchain_wallet_accounts {
            let account = Self::verified_account(&seed, network, account)?;
            if !derived_accounts.contains(&account) {
                derived_accounts.push(account);
            }
        }

        let store = Store::open(&storage_path, network, &seed.seed_id()?)?;

        let primary_account = OnchainWalletAccount::account_zero(config.address_type);
        let (primary_wallet, primary_persister, primary_row, primary_created) =
            open_account(&store, &seed, network, primary_account)?;

        let mut additional = Vec::new();
        let mut rows = vec![(primary_account, primary_row, primary_created)];
        let others = monitored
            .iter()
            .map(|address_type| OnchainWalletAccount::account_zero(*address_type))
            .chain(derived_accounts.iter().copied());
        for account in others {
            // Any account that fails to load fails the whole open: a wallet that silently
            // lacks one would show a lower balance as if it were true.
            let (wallet, persister, row, created) = open_account(&store, &seed, network, account)?;
            rows.push((account, row, created));
            additional.push((account, wallet, persister));
        }

        // An account the wallet is opened without stays loaded, hidden, while a stored
        // broadcast needs it.
        let sends = send::SendBook::new(store.load_broadcasts()?, store.load_retired_broadcasts()?);
        for account in store.accounts()? {
            if sends.is_empty() || rows.iter().any(|(loaded, _, _)| *loaded == account) {
                continue;
            }
            let (wallet, persister, row, created) = open_account(&store, &seed, network, account)?;
            if sends.needs(&wallet) {
                rows.push((account, row, created));
                additional.push((account, wallet, persister));
            }
        }

        let stored = output_total(&primary_wallet)
            + additional
                .iter()
                .map(|(_, wallet, _)| output_total(wallet))
                .sum::<u128>();
        if stored > MAX_WALLET_OUTPUT_SATS {
            return Err(output_total_exceeded());
        }

        let aggregate = AggregateWallet::new(
            primary_wallet,
            primary_persister,
            primary_account,
            additional,
        );
        let mut state = WalletState {
            aggregate,
            primary: config.address_type,
            monitored,
            derived_accounts,
            meta: HashMap::new(),
            next_instance: 0,
            changes: 0,
            store,
            sends,
        };
        for (account, row, created) in rows {
            state.register(account, row, created);
        }
        log::info!(
            "onchain wallet: opened with {} accounts from the store",
            state.meta.len()
        );

        let wallet = Self {
            network,
            seed,
            include_untrusted_pending_in_spendable: config.include_untrusted_pending_in_spendable,
            state: Mutex::new(Some(state)),
            server: Mutex::new(ServerState {
                url,
                generation: 0,
                source: None,
            }),
            connector,
            sync_gate: Arc::new(tokio::sync::Mutex::new(())),
            finished_syncs: AtomicU64::new(0),
            last_sync: Mutex::new(None),
            signals: Arc::new(SyncSignals {
                stopped: AtomicBool::new(false),
                server_generation: AtomicU64::new(0),
            }),
            full_scan_script_limit: AtomicU32::new(MAX_FULL_SCAN_SCRIPTS),
            prepared_ttl_secs: AtomicU64::new(send::DEFAULT_PREPARED_TTL_SECS),
            eviction_grace_secs: AtomicU64::new(send::DEFAULT_EVICTION_GRACE_SECS),
            misses_before_drop: AtomicU32::new(send::DEFAULT_MISSES_BEFORE_DROP),
            unknown_dismiss_age_secs: AtomicU64::new(send::DEFAULT_UNKNOWN_DISMISS_AGE_SECS),
            freed_sends: Mutex::new(Vec::new()),
            lookup_turn: AtomicU64::new(0),
            #[cfg(test)]
            panic_in_dispatch: AtomicBool::new(false),
            #[cfg(test)]
            change_place_for_test: AtomicU64::new(u64::MAX),
        };
        wallet.reconcile_broadcasts();
        Ok(wallet)
    }

    fn verified_account(
        seed: &Seed,
        network: Network,
        config: &OnchainWalletAccountConfig,
    ) -> Result<OnchainWalletAccount, OnchainWalletError> {
        validate_account_index(config.account_index)?;
        let expected =
            derive_account_xpub_string(seed, network, config.address_type, config.account_index)?;
        if config.xpub.trim() != expected {
            return Err(OnchainWalletError::AccountXpubMismatch);
        }
        Ok(OnchainWalletAccount {
            address_type: config.address_type,
            account_index: config.account_index,
        })
    }

    /// The wallet state. A panic while it was locked may have left the wallets half changed,
    /// so the wallet then refuses every call until it is stopped and opened again.
    fn lock_state(&self) -> Result<MutexGuard<'_, Option<WalletState>>, OnchainWalletError> {
        self.state.lock().map_err(|_| {
            OnchainWalletError::internal(
                "an earlier panic left the wallet unusable; stop it and open it again",
            )
        })
    }

    fn with_state<T>(
        &self,
        work: impl FnOnce(&mut WalletState) -> Result<T, OnchainWalletError>,
    ) -> Result<T, OnchainWalletError> {
        let mut guard = self.lock_state()?;
        let state = guard.as_mut().ok_or(OnchainWalletError::WalletStopped)?;
        work(state)
    }

    /// Like [`Self::with_state`] for work that only reads. A panic in it is returned as an
    /// error and leaves the wallet usable, since nothing was changed halfway.
    fn read_state<T>(
        &self,
        work: impl FnOnce(&WalletState) -> Result<T, OnchainWalletError>,
    ) -> Result<T, OnchainWalletError> {
        let guard = self.lock_state()?;
        let state = guard.as_ref().ok_or(OnchainWalletError::WalletStopped)?;
        catch_panic(|| work(state), OnchainWalletError::internal)
    }

    // ── Blocking bodies of the exported calls ───────────────────────────

    fn balance_blocking(&self) -> Result<OnchainWalletBalance, OnchainWalletError> {
        self.read_state(|state| {
            let totals = coins::totals(&state.aggregate, |account| state.shown(account));
            Ok(OnchainWalletBalance {
                total_sats: totals.total(),
                spendable_sats: totals.spendable(self.include_untrusted_pending_in_spendable),
                confirmed_sats: totals.confirmed,
                trusted_pending_sats: totals.trusted_pending,
                untrusted_pending_sats: totals.untrusted_pending,
                immature_sats: totals.immature,
            })
        })
    }

    fn account_balance_blocking(
        &self,
        account: OnchainWalletAccount,
    ) -> Result<OnchainAddressTypeBalance, OnchainWalletError> {
        self.read_state(|state| {
            state.shown_wallet(&account)?;
            let totals = coins::totals(&state.aggregate, |other| *other == account);
            Ok(OnchainAddressTypeBalance {
                total_sats: totals.total(),
                spendable_sats: totals.spendable(self.include_untrusted_pending_in_spendable),
            })
        })
    }

    fn new_address_blocking(
        &self,
        account: Option<OnchainWalletAccount>,
    ) -> Result<OnchainAddressInfo, OnchainWalletError> {
        self.with_state(|state| {
            let account = account.unwrap_or_else(|| state.primary_account());
            state.shown_wallet(&account)?;
            // Counted before the attempt: a failed write still leaves the index revealed.
            state.changes += 1;
            let info = state
                .aggregate
                .wallets_mut()
                .get_mut(&account)
                .ok_or(OnchainWalletError::AccountNotRegistered)?
                .reveal_next_address(KeychainKind::External);
            // When the write fails the address is not handed out; its index stays staged
            // and goes out with the next write, so it is skipped and never given to two
            // payers.
            Self::commit(state, Vec::new(), Vec::new())?;
            Ok(address_info(info))
        })
    }

    fn address_infos_blocking(
        &self,
        account: OnchainWalletAccount,
        keychain: OnchainKeychainKind,
        start_index: u32,
        count: u32,
    ) -> Result<Vec<OnchainAddressInfo>, OnchainWalletError> {
        self.read_state(|state| {
            use bdk_wallet_aggregate::Error;
            state.shown_wallet(&account)?;
            state
                .aggregate
                .address_infos_for(&account, keychain.into(), start_index, count)
                .map(|infos| infos.into_iter().map(address_info).collect())
                .map_err(|error| match error {
                    Error::WalletNotFound => OnchainWalletError::AccountNotRegistered,
                    Error::InvalidQuantity => OnchainWalletError::InvalidIndex,
                    other => OnchainWalletError::internal(other.to_string()),
                })
        })
    }

    fn reveal_blocking(
        &self,
        account: OnchainWalletAccount,
        index: u32,
    ) -> Result<(), OnchainWalletError> {
        self.with_state(|state| {
            let wallet = state.shown_wallet(&account)?;
            if index > MAX_DERIVATION_INDEX {
                return Err(OnchainWalletError::InvalidIndex);
            }
            // Nothing revealed yet counts as one before index 0.
            let max_index = match wallet.derivation_index(KeychainKind::External) {
                Some(last) => last.saturating_add(MAX_REVEAL_AHEAD),
                None => MAX_REVEAL_AHEAD - 1,
            }
            .min(MAX_DERIVATION_INDEX);
            if index > max_index {
                return Err(OnchainWalletError::RevealLimitExceeded { max_index });
            }
            state.changes += 1;
            let wallet = state
                .aggregate
                .wallets_mut()
                .get_mut(&account)
                .ok_or(OnchainWalletError::AccountNotRegistered)?;
            let _ = wallet
                .reveal_addresses_to(KeychainKind::External, index)
                .count();
            Self::commit(state, Vec::new(), Vec::new())
        })
    }

    fn add_address_type_blocking(
        &self,
        address_type: OnchainAddressType,
    ) -> Result<(), OnchainWalletError> {
        self.with_state(|state| {
            if state.primary == address_type {
                return Err(OnchainWalletError::AddressTypeIsPrimary);
            }
            if state.monitored.contains(&address_type) {
                return Err(OnchainWalletError::AddressTypeAlreadyMonitored);
            }
            let account = OnchainWalletAccount::account_zero(address_type);
            self.load_into(state, account)?;
            state.monitored.push(address_type);
            Ok(())
        })
    }

    /// Loads `account` into the aggregate unless it is there already.
    fn load_into(
        &self,
        state: &mut WalletState,
        account: OnchainWalletAccount,
    ) -> Result<(), OnchainWalletError> {
        if state.aggregate.wallet(&account).is_some() {
            return Ok(());
        }
        let (wallet, persister, row, created) =
            open_account(&state.store, &self.seed, self.network, account)?;
        let loaded: u128 = state.aggregate.wallets().values().map(output_total).sum();
        if loaded + output_total(&wallet) > MAX_WALLET_OUTPUT_SATS {
            return Err(output_total_exceeded());
        }
        state
            .aggregate
            .add_wallet(account, wallet, persister)
            .map_err(|error| OnchainWalletError::internal(error.to_string()))?;
        state.register(account, row, created);
        Ok(())
    }

    /// Unloads `account`, unless a stored broadcast needs it: then it stays loaded and
    /// the caller hides it. Its stored data stays, so loading it again needs no full scan.
    fn unload_from(
        state: &mut WalletState,
        account: OnchainWalletAccount,
    ) -> Result<(), OnchainWalletError> {
        if let Some(wallet) = state.aggregate.wallet(&account) {
            if state.sends.needs(wallet) {
                return Ok(());
            }
            // A change an earlier failed write left staged would be lost with the wallet.
            Self::commit(state, Vec::new(), Vec::new())?;
        }
        use bdk_wallet_aggregate::Error;
        match state.aggregate.remove_wallet(account) {
            Ok(()) | Err(Error::WalletNotFound) => {}
            Err(Error::CannotRemovePrimary) => {
                return Err(OnchainWalletError::AddressTypeIsPrimary)
            }
            Err(error) => return Err(OnchainWalletError::internal(error.to_string())),
        }
        state.meta.remove(&account);
        state.changes += 1;
        Ok(())
    }

    /// Unloads the hidden accounts that no stored broadcast needs any more.
    fn unload_unneeded(state: &mut WalletState) {
        for account in state.loaded_accounts() {
            if !state.shown(&account) && Self::unload_from(state, account).is_err() {
                log::warn!("onchain wallet: a hidden account was not unloaded");
            }
        }
    }

    fn remove_address_type_blocking(
        &self,
        address_type: OnchainAddressType,
    ) -> Result<(), OnchainWalletError> {
        self.with_state(|state| {
            if state.primary == address_type {
                return Err(OnchainWalletError::AddressTypeIsPrimary);
            }
            if !state.monitored.contains(&address_type) {
                return Err(OnchainWalletError::AddressTypeNotMonitored);
            }
            Self::unload_from(state, OnchainWalletAccount::account_zero(address_type))?;
            state
                .monitored
                .retain(|monitored| *monitored != address_type);
            Ok(())
        })
    }

    fn set_primary_blocking(
        &self,
        address_type: OnchainAddressType,
    ) -> Result<(), OnchainWalletError> {
        self.with_state(|state| {
            let old_primary = state.primary;
            if address_type == old_primary {
                return Ok(());
            }
            let account = OnchainWalletAccount::account_zero(address_type);
            self.load_into(state, account)?;
            state
                .aggregate
                .set_primary(account)
                .map_err(|error| OnchainWalletError::internal(error.to_string()))?;
            state.primary = address_type;
            state
                .monitored
                .retain(|monitored| *monitored != address_type);
            if !state.monitored.contains(&old_primary) {
                state.monitored.push(old_primary);
            }
            Ok(())
        })
    }

    fn add_account_blocking(
        &self,
        config: OnchainWalletAccountConfig,
    ) -> Result<(), OnchainWalletError> {
        let account = Self::verified_account(&self.seed, self.network, &config)?;
        self.with_state(|state| {
            self.load_into(state, account)?;
            if !state.derived_accounts.contains(&account) {
                state.derived_accounts.push(account);
            }
            Ok(())
        })
    }

    fn remove_account_blocking(
        &self,
        account: OnchainWalletAccount,
    ) -> Result<(), OnchainWalletError> {
        validate_account_index(account.account_index)?;
        self.with_state(|state| {
            if !state.derived_accounts.contains(&account) {
                return Err(OnchainWalletError::AccountNotRegistered);
            }
            Self::unload_from(state, account)?;
            state.derived_accounts.retain(|derived| *derived != account);
            Ok(())
        })
    }

    fn list_utxos_blocking(&self) -> Result<Vec<OnchainWalletUtxo>, OnchainWalletError> {
        self.read_state(|state| {
            let mut utxos = Vec::new();
            for account in state.shown_accounts() {
                let Some(wallet) = state.aggregate.wallet(&account) else {
                    continue;
                };
                for output in wallet.list_unspent() {
                    let confirmation_height = match &output.chain_position {
                        ChainPosition::Confirmed { anchor, .. } => Some(anchor.block_id.height),
                        ChainPosition::Unconfirmed { .. } => None,
                    };
                    utxos.push(OnchainWalletUtxo {
                        txid: output.outpoint.txid.to_string(),
                        vout: output.outpoint.vout,
                        value_sats: output.txout.value.to_sat(),
                        address: Address::from_script(&output.txout.script_pubkey, self.network)
                            .ok()
                            .map(|address| address.to_string()),
                        account,
                        keychain: output.keychain.into(),
                        derivation_index: output.derivation_index,
                        is_confirmed: confirmation_height.is_some(),
                        confirmation_height,
                    });
                }
            }
            Ok(utxos)
        })
    }

    fn list_transactions_blocking(
        &self,
    ) -> Result<Vec<OnchainWalletTransaction>, OnchainWalletError> {
        self.read_state(|state| {
            // A transaction between two accounts is in both wallets; it is listed once, as
            // confirmed only when every wallet that has it agrees on the block.
            //
            struct Listed {
                tx: Arc<Transaction>,
                entry: OnchainWalletTransaction,
            }
            let shown: Vec<&AccountWallet> = state
                .aggregate
                .wallets()
                .iter()
                .filter(|(account, _)| state.shown(account))
                .map(|(_, wallet)| wallet)
                .collect();
            let mut by_txid: HashMap<bitcoin::Txid, Listed> = HashMap::new();
            for wallet in &shown {
                for wallet_tx in wallet.transactions() {
                    let txid = wallet_tx.tx_node.txid;
                    let (confirmation, first_seen, last_seen) = match wallet_tx.chain_position {
                        ChainPosition::Confirmed { anchor, .. } => (Some(anchor), None, None),
                        ChainPosition::Unconfirmed {
                            first_seen,
                            last_seen,
                        } => (None, first_seen, last_seen),
                    };
                    match by_txid.get_mut(&txid) {
                        None => {
                            let entry = OnchainWalletTransaction {
                                txid: txid.to_string(),
                                amount_sats: 0,
                                fee_sats: None,
                                is_confirmed: confirmation.is_some(),
                                confirmation_height: confirmation
                                    .map(|anchor| anchor.block_id.height),
                                confirmation_block_hash: confirmation
                                    .map(|anchor| anchor.block_id.hash.to_string()),
                                confirmation_time: confirmation
                                    .map(|anchor| anchor.confirmation_time),
                                first_seen,
                                last_seen,
                            };
                            by_txid.insert(
                                txid,
                                Listed {
                                    tx: Arc::clone(&wallet_tx.tx_node.tx),
                                    entry,
                                },
                            );
                        }
                        Some(listed) => {
                            let known = &mut listed.entry;
                            let same_block = known.confirmation_block_hash
                                == confirmation.map(|anchor| anchor.block_id.hash.to_string());
                            if !same_block {
                                known.is_confirmed = false;
                                known.confirmation_height = None;
                                known.confirmation_block_hash = None;
                                known.confirmation_time = None;
                            }
                            known.first_seen = match (known.first_seen, first_seen) {
                                (Some(a), Some(b)) => Some(a.min(b)),
                                (a, b) => a.or(b),
                            };
                            known.last_seen = known.last_seen.max(last_seen);
                        }
                    }
                }
            }
            let mut transactions: Vec<OnchainWalletTransaction> = by_txid
                .into_values()
                .map(|listed| {
                    let Listed { tx, mut entry } = listed;
                    // Every account the app sees is asked, also one that does not list the
                    // transaction: an account that has not synced a spend of its coin yet
                    // still knows the coin. Each counts only its own scripts, one lookup
                    // per input and output, so the sums are the whole wallet's. Looking the
                    // transaction up by txid would walk each history again every time.
                    let (mut sent, mut received) = (0u128, 0u128);
                    for wallet in &shown {
                        let (wallet_sent, wallet_received) = wallet.sent_and_received(&tx);
                        sent += u128::from(wallet_sent.to_sat());
                        received += u128::from(wallet_received.to_sat());
                    }
                    let net = i128::try_from(received).unwrap_or(i128::MAX)
                        - i128::try_from(sent).unwrap_or(i128::MAX);
                    entry.amount_sats =
                        i64::try_from(net).unwrap_or(if net < 0 { i64::MIN } else { i64::MAX });
                    entry.fee_sats = transaction_fee(&state.aggregate, &tx);
                    entry
                })
                .collect();
            // Unconfirmed first, then newest block first; the txid makes the order stable.
            transactions.sort_by(|a, b| {
                let key = |tx: &OnchainWalletTransaction| {
                    (
                        tx.is_confirmed,
                        std::cmp::Reverse(tx.confirmation_height),
                        std::cmp::Reverse(tx.last_seen),
                    )
                };
                key(a).cmp(&key(b)).then_with(|| a.txid.cmp(&b.txid))
            });
            Ok(transactions)
        })
    }

    fn status_blocking(&self) -> Result<OnchainWalletStatus, OnchainWalletError> {
        let (tip_hash, tip_height, latest_sync_timestamp) = self.read_state(|state| {
            let (hash, height) = state.aggregate.current_best_block();
            let mut oldest = Some(u64::MAX);
            for account in state.shown_accounts() {
                let synced = state.meta.get(&account).and_then(|meta| meta.last_sync_at);
                oldest = match (oldest, synced) {
                    (Some(oldest), Some(synced)) => Some(oldest.min(synced)),
                    _ => None,
                };
            }
            Ok((hash, height, oldest.filter(|at| *at != u64::MAX)))
        })?;
        let electrum_url = lock_or_recover(&self.server, "onchain wallet server")
            .url
            .clone();
        Ok(OnchainWalletStatus {
            tip_height,
            tip_hash: tip_hash.to_string(),
            latest_sync_timestamp,
            electrum_url,
        })
    }

    fn set_server_blocking(&self, electrum_url: String) -> Result<(), OnchainWalletError> {
        let url = validate_server_url(&electrum_url)?;
        // Under the state lock, so a sync that is applying its result sees the old or the new
        // server and nothing in between.
        self.with_state(|state| {
            let mut server = lock_or_recover(&self.server, "onchain wallet server");
            if server.url != url {
                // What the old server missed says nothing of the new one. A write that
                // fails is repeated with the next one.
                let forgotten = state.sends.forget_misses();
                if Self::commit(state, forgotten, Vec::new()).is_err() {
                    log::warn!("onchain wallet: the misses of the old server are not stored as forgotten yet");
                }
                server.url = url;
                server.generation += 1;
                server.source = None;
                // A sync on the old server sees this at its next request.
                self.signals
                    .server_generation
                    .store(server.generation, Ordering::Release);
            }
            Ok(())
        })
    }

    fn stop_blocking(&self) {
        // A running sync sees this at its next request and ends.
        self.signals.stopped.store(true, Ordering::Release);
        // A panic under the lock may have left the wallets half changed. What they have
        // staged is then not written: the store keeps what the last whole write left.
        let whole = !self.state.is_poisoned();
        // Recovering a poisoned lock is safe here: the state is only dropped.
        let state = lock_or_recover(&self.state, "onchain wallet state").take();
        if let Some(mut state) = state {
            if !whole {
                log::warn!("onchain wallet: stopping after a panic, staged changes not written");
            } else if let Err(error) = Self::commit(&mut state, Vec::new(), Vec::new()) {
                // Last chance for a change that an earlier failed write left staged.
                log::warn!("onchain wallet: stopping with an unwritten change: {error}");
            }
        }
        lock_or_recover(&self.server, "onchain wallet server").source = None;
    }

    // ── Sync ────────────────────────────────────────────────────────────

    /// The connection to the current server, opened when there is none. Connecting happens
    /// with no lock held.
    fn chain_source(&self) -> Result<(Arc<dyn ChainSource>, u64), OnchainWalletError> {
        let (url, generation) = {
            let server = lock_or_recover(&self.server, "onchain wallet server");
            if let Some(source) = &server.source {
                return Ok((Arc::clone(source), server.generation));
            }
            (server.url.clone(), server.generation)
        };
        let source = (self.connector)(&url, self.network)?;
        let mut server = lock_or_recover(&self.server, "onchain wallet server");
        if server.generation != generation {
            return Err(OnchainWalletError::SyncSuperseded);
        }
        server.source = Some(Arc::clone(&source));
        Ok((source, generation))
    }

    fn drop_chain_source(&self, generation: u64) {
        let mut server = lock_or_recover(&self.server, "onchain wallet server");
        if server.generation == generation {
            server.source = None;
        }
    }

    /// Takes every account's request under the state lock.
    fn plan_sync(
        &self,
        mode: &SyncMode,
        wanted: &SyncWanted,
    ) -> Result<SyncPlan, OnchainWalletError> {
        let script_limit = self.full_scan_script_limit.load(Ordering::Acquire);
        self.with_state(|state| {
            let mut planned = Vec::new();
            for account in state.loaded_accounts() {
                let Some(meta) = state.meta.get(&account).copied() else {
                    continue;
                };
                let full_scan = matches!(mode, SyncMode::FullScan { .. }) || !meta.full_scanned;
                let wallet = state
                    .aggregate
                    .wallet(&account)
                    .ok_or(OnchainWalletError::AccountNotRegistered)?;
                let scan_limit_hit = Arc::new(AtomicBool::new(false));
                let request = if full_scan {
                    let mut request =
                        FullScanRequest::builder().chain_tip(wallet.latest_checkpoint());
                    for (keychain, scripts) in wallet.all_unbounded_spk_iters() {
                        // As BDK's own `start_full_scan`: the server code asks about every
                        // revealed script and counts unused ones towards the stop gap only
                        // past the last revealed one. Without it a scan would stop at a gap
                        // between two addresses the wallet handed out.
                        let last_revealed = wallet.derivation_index(keychain);
                        if let Some(last_revealed) = last_revealed {
                            request = request.last_revealed_for_keychain(keychain, last_revealed);
                        }
                        let revealed = last_revealed.map_or(0, |last| last.saturating_add(1));
                        request = request.spks_for_keychain(
                            keychain,
                            ScanScripts {
                                scripts,
                                handed_out: 0,
                                // The revealed scripts are known to exist, so the limit
                                // counts from the first one after them.
                                limit: revealed.saturating_add(script_limit),
                                limit_hit: Arc::clone(&scan_limit_hit),
                                wanted: wanted.clone(),
                            },
                        );
                    }
                    AccountRequest::FullScan(request.build())
                } else {
                    AccountRequest::Incremental(incremental_request(wallet))
                };
                planned.push(PlannedSync {
                    account,
                    instance: meta.instance,
                    request,
                    scan_limit_hit,
                });
            }
            Ok(SyncPlan {
                accounts: planned,
                cached_txs: state.aggregate.cached_txs(),
                changes: state.changes,
                tracked: state.sends.tracked(&state.aggregate),
                uncounted: state.sends.uncounted(&state.aggregate),
            })
        })
    }

    /// Brings the stored broadcasts in line with the wallets as they were loaded. A failed
    /// write is repeated with the next one.
    fn reconcile_broadcasts(&self) {
        let reconciled = self.with_state(|state| {
            self.settle_broadcasts(state, &HashSet::new(), &send::Misses::default(), None)
        });
        if let Err(error) = reconciled {
            log::warn!("onchain wallet: stored broadcasts were not reconciled");
            log::debug!("onchain wallet: reconcile failure: {error}");
        }
    }

    /// Keeps a sync's times in order with the stored ones, which a device whose clock was
    /// set back would not: a transaction the server lists counts although it was dropped
    /// at a later time on the clock, and one a sync may drop is dropped although it was
    /// seen at a later time.
    fn order_times(aggregate: &Aggregate, update: &mut Update) {
        let stored = |txid: Txid| {
            let mut seen = None;
            let mut evicted = None;
            for wallet in aggregate.wallets().values() {
                let graph = wallet.tx_graph();
                seen = seen.max(graph.get_tx_node(txid).and_then(|node| node.last_seen));
                evicted = evicted.max(graph.get_last_evicted(txid));
            }
            (seen, evicted)
        };
        let tx_update = &mut update.tx_update;
        tx_update.seen_ats = std::mem::take(&mut tx_update.seen_ats)
            .into_iter()
            .map(|(txid, at)| match stored(txid).1 {
                Some(evicted) if evicted >= at => (txid, evicted.saturating_add(1)),
                _ => (txid, at),
            })
            .collect();
        tx_update.evicted_ats = std::mem::take(&mut tx_update.evicted_ats)
            .into_iter()
            .map(|(txid, at)| match stored(txid).0 {
                Some(seen) if seen > at => (txid, seen),
                _ => (txid, at),
            })
            .collect();
    }

    /// The unconfirmed transactions in a sync's answers that the wallet handed a rival of
    /// to a server after the sync took its requests: a fee bump of one, or another send
    /// on a coin of one. The server's word that it has such a transaction is older than
    /// the send, and taking it would put the replaced transaction back in front of its
    /// replacement until the next sync. The next sync asks again.
    fn outdated_by_sends(
        state: &WalletState,
        planned: &HashMap<Txid, send::Tracked>,
        fetched: &[(OnchainWalletAccount, u64, Update, OnchainSyncKind)],
    ) -> HashSet<Txid> {
        let spent_since = state.sends.spent_since(planned);
        let mut outdated = HashSet::new();
        if spent_since.is_empty() {
            return outdated;
        }
        let seen: HashSet<Txid> = fetched
            .iter()
            .flat_map(|(_, _, update, _)| update.tx_update.seen_ats.iter())
            .map(|(txid, _)| *txid)
            .collect();
        for txid in seen {
            let listed = fetched
                .iter()
                .flat_map(|(_, _, update, _)| update.tx_update.txs.iter())
                .find(|tx| tx.compute_txid() == txid)
                .cloned();
            let known = || {
                state
                    .aggregate
                    .wallets()
                    .values()
                    .find_map(|wallet| wallet.tx_graph().get_tx(txid))
            };
            let Some(tx) = listed.or_else(known) else {
                continue;
            };
            let rival = tx
                .input
                .iter()
                .filter_map(|input| spent_since.get(&input.previous_output))
                .any(|senders| senders.iter().any(|sender| *sender != txid));
            if rival {
                outdated.insert(txid);
            }
        }
        outdated
    }

    /// Applies one account's update to its wallet and queues its sync time for the write
    /// that stores the update.
    fn apply_account_update(
        state: &mut WalletState,
        account: OnchainWalletAccount,
        update: Update,
        kind: OnchainSyncKind,
        at: u64,
    ) -> Result<(), OnchainWalletError> {
        check_output_total(&state.aggregate, account, &update)?;
        let wallet = state
            .aggregate
            .wallets_mut()
            .get_mut(&account)
            .ok_or(OnchainWalletError::AccountNotRegistered)?;
        // The events are dropped until the wallet stores them; they will be queued on the
        // persister here, so they commit with the change set that caused them.
        wallet
            .apply_update_events(update)
            .map_err(|error| OnchainWalletError::SyncFailed {
                reason: error.to_string(),
            })?;
        let persister = state
            .aggregate
            .persisters_mut()
            .get_mut(&account)
            .ok_or(OnchainWalletError::AccountNotRegistered)?;
        persister.queue(SideWrite::Synced {
            full_scan: kind == OnchainSyncKind::FullScan,
            at,
        });
        Ok(())
    }

    fn sync_blocking(&self, mode: SyncMode) -> Result<FinishedSync, OnchainWalletError> {
        let started = Instant::now();
        let wanted = SyncWanted {
            signals: Arc::clone(&self.signals),
            server_generation: self.signals.server_generation.load(Ordering::Acquire),
        };
        let SyncPlan {
            accounts: planned,
            cached_txs,
            changes: planned_changes,
            tracked,
            uncounted,
        } = self.plan_sync(&mode, &wanted)?;
        let stop_gap = match mode {
            SyncMode::Auto => DEFAULT_STOP_GAP,
            SyncMode::FullScan { stop_gap } => stop_gap,
        } as usize;

        // No lock is held from here until the results are applied.
        let (source, server_generation) = self.chain_source()?;
        if server_generation != wanted.server_generation {
            return Err(OnchainWalletError::SyncSuperseded);
        }
        source.populate_tx_cache(cached_txs);
        let mut fetched = Vec::new();
        let mut failure = None;
        for PlannedSync {
            account,
            instance,
            request,
            scan_limit_hit,
        } in planned
        {
            // A stop or a server change ends the sync here, and inside a full scan between
            // two scripts. Nothing fetched so far is applied: it came from the old server,
            // or the wallet is gone.
            wanted.check()?;
            let (update, kind) = match request {
                AccountRequest::FullScan(request) => (
                    source.full_scan(request, stop_gap).map(Update::from),
                    OnchainSyncKind::FullScan,
                ),
                AccountRequest::Incremental(request) => (
                    source.sync(request).map(Update::from),
                    OnchainSyncKind::Incremental,
                ),
            };
            // A scan cut short looks finished to the server code, so its result is partial.
            wanted.check()?;
            let update = update.and_then(|update| {
                if scan_limit_hit.load(Ordering::Acquire) {
                    return Err(OnchainWalletError::SyncFailed {
                        reason: "the server reports payments at more addresses than a full scan \
                                 follows"
                            .into(),
                    });
                }
                validate_update(&update).map(|()| update)
            });
            match update {
                Ok(update) => fetched.push((account, instance, update, kind)),
                Err(error) => {
                    // The server's own words stay at debug level: they can name a transaction.
                    log::warn!("onchain wallet: sync of an account failed");
                    log::debug!("onchain wallet: sync failure: {error}");
                    if needs_reconnect(&error) {
                        self.drop_chain_source(server_generation);
                    }
                    // The accounts share one connection, so the others would fail too.
                    failure = Some(error);
                    break;
                }
            }
        }

        // A history the sync read without a transaction this wallet broadcast is not enough
        // to drop it: the server is asked again, for the history of one script of the
        // transaction, still with no lock held. The same goes for one the wallets do not
        // count, like a fee bump whose answer was lost: no request of theirs covers it.
        // A lookup by txid would not do: servers answer those from a cache that keeps
        // transactions which left the mempool.
        let mut listed: HashMap<Txid, Option<bool>> = HashMap::new();
        let mut to_ask: Vec<Txid> = Vec::new();
        for (_, _, update, _) in &fetched {
            to_ask.extend(update.tx_update.evicted_ats.iter().map(|(txid, _)| *txid));
        }
        if failure.is_none() {
            to_ask.extend(uncounted);
        }
        to_ask.retain(|txid| tracked.contains_key(txid));
        to_ask.sort();
        to_ask.dedup();
        if failure.is_none() && !to_ask.is_empty() {
            // No more than a few per sync, each sync starting where the last one stopped.
            let turn = self.lookup_turn.fetch_add(1, Ordering::AcqRel);
            let asked = to_ask.len().min(send::MAX_LOOKUPS_PER_SYNC);
            let start = usize::try_from(turn).unwrap_or(0).wrapping_mul(asked) % to_ask.len();
            to_ask.rotate_left(start);
            for txid in to_ask.into_iter().take(asked) {
                wanted.check()?;
                let Some(script) = tracked.get(&txid).map(|tracked| &tracked.script) else {
                    continue;
                };
                match source.transaction_listed(txid, script) {
                    Ok(answer) => {
                        listed.insert(txid, answer);
                    }
                    Err(error) => {
                        // The connection is the reason, and the next lookup would wait
                        // for the same timeout. The rest is asked in the next sync.
                        log::debug!("onchain wallet: transaction lookup failed: {error}");
                        if needs_reconnect(&error) {
                            self.drop_chain_source(server_generation);
                        }
                        break;
                    }
                }
            }
        }

        let result = {
            let mut guard = self.lock_state()?;
            let state = guard.as_mut().ok_or(OnchainWalletError::WalletStopped)?;
            // The server only changes under the state lock, so it cannot change after this check.
            if lock_or_recover(&self.server, "onchain wallet server").generation
                != server_generation
            {
                return Err(OnchainWalletError::SyncSuperseded);
            }
            let mut synced_accounts = Vec::new();
            let mut superseded = false;
            let mut observed: HashSet<Txid> = HashSet::new();
            let gone: HashSet<Txid> = fetched
                .iter()
                .flat_map(|(_, _, update, _)| update.tx_update.evicted_ats.iter())
                .map(|(txid, _)| *txid)
                .collect();
            let lost = self.lost_by_server(state, &tracked, &listed, &gone);
            // What the server has, before any of it is applied.
            let mut seen: HashSet<Txid> = listed
                .iter()
                .filter(|(_, answer)| **answer == Some(true))
                .map(|(txid, _)| *txid)
                .collect();
            for (_, _, update, _) in &fetched {
                seen.extend(update.tx_update.seen_ats.iter().map(|(txid, _)| *txid));
                seen.extend(update.tx_update.anchors.iter().map(|(_, txid)| *txid));
            }
            let misses = self.lost_twice(state, lost, &seen);
            let lost = &misses.twice;
            let counted_before = state.sends.counted(&state.aggregate);
            // What the server said of a transaction before this wallet replaced it, or
            // sent another in its place, is out of date.
            let outdated = Self::outdated_by_sends(state, &tracked, &fetched);
            let at = now_secs();
            for (account, instance, mut update, kind) in fetched {
                // An account unloaded, or unloaded and loaded again, since the plan.
                if state.meta.get(&account).map(|meta| meta.instance) != Some(instance) {
                    superseded = true;
                    continue;
                }
                update
                    .tx_update
                    .evicted_ats
                    .retain(|(txid, _)| Self::may_evict(state, *txid, lost));
                update
                    .tx_update
                    .seen_ats
                    .retain(|(txid, _)| !outdated.contains(txid));
                Self::order_times(&state.aggregate, &mut update);
                observed.extend(update.tx_update.seen_ats.iter().map(|(txid, _)| *txid));
                observed.extend(update.tx_update.anchors.iter().map(|(_, txid)| *txid));
                match Self::apply_account_update(state, account, update, kind, at) {
                    Ok(()) => synced_accounts.push(OnchainAccountSyncResult { account, kind }),
                    Err(error) => {
                        log::warn!("onchain wallet: sync result of an account not applied");
                        log::debug!("onchain wallet: apply failure: {error}");
                        failure.get_or_insert(error);
                    }
                }
            }
            // The wallets are what they are now, whatever failed above; the stored
            // broadcasts follow them. The updates, their sync times and the rows go out in
            // one write. When it fails everything stays applied in memory and staged, and
            // the next write stores it; no account is marked synced, so nothing is skipped
            // after a restart.
            match self.settle_broadcasts(state, &observed, &misses, Some(&counted_before)) {
                Ok(()) => {
                    for synced in &synced_accounts {
                        if let Some(meta) = state.meta.get_mut(&synced.account) {
                            meta.last_sync_at = Some(at);
                            if synced.kind == OnchainSyncKind::FullScan {
                                meta.full_scanned = true;
                            }
                        }
                    }
                }
                Err(error) => {
                    log::warn!("onchain wallet: sync results were not stored");
                    log::debug!("onchain wallet: store failure: {error}");
                    failure.get_or_insert(error);
                }
            }
            if let Some(error) = failure {
                return Err(error);
            }
            if superseded {
                return Err(OnchainWalletError::SyncSuperseded);
            }
            Self::unload_unneeded(state);
            synced_accounts.retain(|synced| state.shown(&synced.account));
            let (_, tip_height) = state.aggregate.current_best_block();
            OnchainSyncResult {
                synced_accounts,
                tip_height,
                joined: false,
            }
        };
        log::info!(
            "onchain wallet: synced {} accounts in {} ms",
            result.synced_accounts.len(),
            started.elapsed().as_millis()
        );
        Ok(FinishedSync {
            sequence: 0,
            server_generation,
            planned_changes,
            result,
        })
    }

    /// Whether a sync that finished while this call waited answers it. It does when it
    /// asked the server now in use about the wallet as it is now: no address was revealed
    /// and no account loaded or unloaded since that sync took its requests.
    fn joinable(&self, finished: &FinishedSync) -> bool {
        let same_server = lock_or_recover(&self.server, "onchain wallet server").generation
            == finished.server_generation;
        let unchanged = self
            .with_state(|state| Ok(state.changes == finished.planned_changes))
            .unwrap_or(false);
        same_server && unchanged
    }

    async fn run_sync(
        self: Arc<Self>,
        mode: SyncMode,
    ) -> Result<OnchainSyncResult, OnchainWalletError> {
        let finished_before = self.finished_syncs.load(Ordering::Acquire);
        // One sync at a time; a later call waits here, in arrival order. The guard moves into
        // the blocking work, so a caller that stops waiting does not let a second sync start
        // beside the one still running.
        let gate = Arc::clone(&self.sync_gate).lock_owned().await;

        let can_join = matches!(mode, SyncMode::Auto);
        blocking("onchain wallet sync", move || {
            let _gate = gate;
            if can_join {
                let last = lock_or_recover(&self.last_sync, "onchain wallet last sync");
                if let Some(finished) = last.as_ref() {
                    if finished.sequence > finished_before && self.joinable(finished) {
                        let mut result = finished.result.clone();
                        result.joined = true;
                        return Ok(result);
                    }
                }
            }
            let mut finished = self.sync_blocking(mode)?;
            finished.sequence = self.finished_syncs.fetch_add(1, Ordering::AcqRel) + 1;
            let result = finished.result.clone();
            *lock_or_recover(&self.last_sync, "onchain wallet last sync") = Some(finished);
            Ok(result)
        })
        .await
    }

    async fn call<T: Send + 'static>(
        self: Arc<Self>,
        name: &'static str,
        work: impl FnOnce(&Self) -> Result<T, OnchainWalletError> + Send + 'static,
    ) -> Result<T, OnchainWalletError> {
        blocking(name, move || work(&self)).await
    }

    /// A call whose work panics with the state locked, as a bug in a mutation would.
    #[cfg(test)]
    pub(super) async fn panic_under_lock_for_test(
        self: Arc<Self>,
    ) -> Result<(), OnchainWalletError> {
        self.call("onchain wallet test", |wallet| {
            wallet.with_state(|_| panic!("mutation blew up"))
        })
        .await
    }

    #[cfg(test)]
    pub(super) fn set_full_scan_script_limit_for_test(&self, limit: u32) {
        self.full_scan_script_limit.store(limit, Ordering::Release);
    }

    /// How many accounts are loaded, hidden ones included.
    #[cfg(test)]
    pub(super) fn loaded_accounts_for_test(&self) -> usize {
        self.lock_state()
            .unwrap()
            .as_ref()
            .unwrap()
            .loaded_accounts()
            .len()
    }

    #[cfg(test)]
    pub(super) fn store_for_test(&self) -> Arc<Store> {
        Arc::clone(&self.lock_state().unwrap().as_ref().unwrap().store)
    }
}

fn account(address_type: OnchainAddressType, account_index: u32) -> OnchainWalletAccount {
    OnchainWalletAccount {
        address_type,
        account_index,
    }
}

fn single(mut infos: Vec<OnchainAddressInfo>) -> Result<OnchainAddressInfo, OnchainWalletError> {
    infos
        .pop()
        .ok_or_else(|| OnchainWalletError::internal("no address was derived"))
}

/// Every call runs its work on a blocking thread and returns a typed error for a panic there.
/// Method names follow ldk-node's `Node` and `OnchainPayment`.
#[uniffi::export(async_runtime = "tokio")]
impl OnchainWallet {
    /// Opens the wallet from the store in the directory `storage_path`, creating the store
    /// when there is none. Makes no network call: balance, transactions and addresses are
    /// those of the last sync, and `sync` brings them up to date.
    ///
    /// A named constructor because it is async: Kotlin has no suspending primary constructor,
    /// so it is `OnchainWallet.open(...)` there and in Swift.
    ///
    /// Fails with `SeedMismatch` or `NetworkMismatch` when the store belongs to another
    /// wallet, `StoreCorrupt` when it cannot be read (see `onchain_wallet_delete_store`), and
    /// `StoreInUse` when another wallet of this process has it open.
    ///
    /// The mnemonic and passphrase are zeroed here once the seed is derived. The seed and the
    /// keys derived from it stay in memory until the wallet is dropped.
    #[uniffi::constructor(name = "open")]
    pub async fn open(
        mnemonic: String,
        passphrase: Option<String>,
        network: CoreNetwork,
        config: OnchainWalletConfig,
        electrum_url: String,
        storage_path: String,
    ) -> Result<Arc<Self>, OnchainWalletError> {
        let mnemonic = zeroize::Zeroizing::new(mnemonic);
        let passphrase = passphrase.map(zeroize::Zeroizing::new);
        blocking("onchain wallet open", move || {
            let seed = Seed::from_mnemonic(&mnemonic, passphrase.as_ref().map(|p| p.as_str()))?;
            Self::open_with_seed(
                seed,
                network.into(),
                config,
                electrum_url,
                storage_path,
                Arc::new(connect_electrum),
            )
            .map(Arc::new)
        })
        .await
    }

    /// Brings the wallet up to date with the Electrum server. An account that was never full
    /// scanned gets a full scan with the default stop gap of 20, the others an incremental
    /// sync. A call made while a sync runs waits for it and returns its result with
    /// `joined = true`, unless the server or the accounts changed since.
    ///
    /// On an error the accounts synced before it are applied and stored.
    pub async fn sync(self: Arc<Self>) -> Result<OnchainSyncResult, OnchainWalletError> {
        self.run_sync(SyncMode::Auto).await
    }

    /// Full scans every loaded account until `stop_gap` unused addresses in a row (20 when
    /// `None`, at most 1000). Waits for a running sync, then runs its own.
    pub async fn full_scan(
        self: Arc<Self>,
        stop_gap: Option<u32>,
    ) -> Result<OnchainSyncResult, OnchainWalletError> {
        let stop_gap = stop_gap.unwrap_or(DEFAULT_STOP_GAP);
        if stop_gap == 0 || stop_gap > MAX_STOP_GAP {
            return Err(OnchainWalletError::invalid_input(format!(
                "stop gap must be between 1 and {MAX_STOP_GAP}"
            )));
        }
        self.run_sync(SyncMode::FullScan { stop_gap }).await
    }

    /// Switches the Electrum server without reopening the wallet. No network call; the next
    /// sync connects. A sync running on the old server fails with `SyncSuperseded`.
    pub async fn set_electrum_server(
        self: Arc<Self>,
        electrum_url: String,
    ) -> Result<(), OnchainWalletError> {
        self.call("onchain wallet set server", move |wallet| {
            wallet.set_server_blocking(electrum_url)
        })
        .await
    }

    /// Chain tip and sync times, from memory.
    pub async fn status(self: Arc<Self>) -> Result<OnchainWalletStatus, OnchainWalletError> {
        self.call("onchain wallet status", Self::status_blocking)
            .await
    }

    /// Releases the store and the server connection. Later calls return `WalletStopped`. Call
    /// it before opening another wallet on the same store or deleting the store, since the
    /// foreign object may be freed late. Stopping twice succeeds.
    pub async fn stop(self: Arc<Self>) -> Result<(), OnchainWalletError> {
        self.call("onchain wallet stop", |wallet| {
            wallet.stop_blocking();
            Ok(())
        })
        .await
    }

    /// Balance over all loaded accounts.
    pub async fn balance(self: Arc<Self>) -> Result<OnchainWalletBalance, OnchainWalletError> {
        self.call("onchain wallet balance", Self::balance_blocking)
            .await
    }

    pub async fn get_balance_for_address_type(
        self: Arc<Self>,
        address_type: OnchainAddressType,
    ) -> Result<OnchainAddressTypeBalance, OnchainWalletError> {
        self.get_balance_for_onchain_wallet_account(address_type, 0)
            .await
    }

    pub async fn get_balance_for_onchain_wallet_account(
        self: Arc<Self>,
        address_type: OnchainAddressType,
        account_index: u32,
    ) -> Result<OnchainAddressTypeBalance, OnchainWalletError> {
        self.call("onchain wallet account balance", move |wallet| {
            wallet.account_balance_blocking(account(address_type, account_index))
        })
        .await
    }

    /// A new receive address of the primary address type. Its index is stored before the
    /// address is returned.
    pub async fn new_address(self: Arc<Self>) -> Result<String, OnchainWalletError> {
        self.new_address_info().await.map(|info| info.address)
    }

    pub async fn new_address_info(
        self: Arc<Self>,
    ) -> Result<OnchainAddressInfo, OnchainWalletError> {
        self.call("onchain wallet new address", |wallet| {
            wallet.new_address_blocking(None)
        })
        .await
    }

    pub async fn new_address_for_type(
        self: Arc<Self>,
        address_type: OnchainAddressType,
    ) -> Result<String, OnchainWalletError> {
        self.new_address_info_for_account(address_type, 0)
            .await
            .map(|info| info.address)
    }

    pub async fn new_address_info_for_type(
        self: Arc<Self>,
        address_type: OnchainAddressType,
    ) -> Result<OnchainAddressInfo, OnchainWalletError> {
        self.new_address_info_for_account(address_type, 0).await
    }

    pub async fn new_address_for_account(
        self: Arc<Self>,
        address_type: OnchainAddressType,
        account_index: u32,
    ) -> Result<String, OnchainWalletError> {
        self.new_address_info_for_account(address_type, account_index)
            .await
            .map(|info| info.address)
    }

    pub async fn new_address_info_for_account(
        self: Arc<Self>,
        address_type: OnchainAddressType,
        account_index: u32,
    ) -> Result<OnchainAddressInfo, OnchainWalletError> {
        self.call("onchain wallet new address", move |wallet| {
            wallet.new_address_blocking(Some(account(address_type, account_index)))
        })
        .await
    }

    /// The address at `index` of a loaded address type, without revealing it.
    pub async fn address_info_for_type_at_index(
        self: Arc<Self>,
        address_type: OnchainAddressType,
        keychain: OnchainKeychainKind,
        index: u32,
    ) -> Result<OnchainAddressInfo, OnchainWalletError> {
        self.address_info_for_account_at_index(address_type, 0, keychain, index)
            .await
    }

    pub async fn address_info_for_account_at_index(
        self: Arc<Self>,
        address_type: OnchainAddressType,
        account_index: u32,
        keychain: OnchainKeychainKind,
        index: u32,
    ) -> Result<OnchainAddressInfo, OnchainWalletError> {
        self.call("onchain wallet address info", move |wallet| {
            wallet
                .address_infos_blocking(account(address_type, account_index), keychain, index, 1)
                .and_then(single)
        })
        .await
    }

    /// Up to 10,000 addresses from `start_index`, without revealing them.
    pub async fn address_infos_for_type(
        self: Arc<Self>,
        address_type: OnchainAddressType,
        keychain: OnchainKeychainKind,
        start_index: u32,
        count: u32,
    ) -> Result<Vec<OnchainAddressInfo>, OnchainWalletError> {
        self.address_infos_for_account(address_type, 0, keychain, start_index, count)
            .await
    }

    pub async fn address_infos_for_account(
        self: Arc<Self>,
        address_type: OnchainAddressType,
        account_index: u32,
        keychain: OnchainKeychainKind,
        start_index: u32,
        count: u32,
    ) -> Result<Vec<OnchainAddressInfo>, OnchainWalletError> {
        self.call("onchain wallet address infos", move |wallet| {
            wallet.address_infos_blocking(
                account(address_type, account_index),
                keychain,
                start_index,
                count,
            )
        })
        .await
    }

    /// Reveals receive addresses up to `index` and stores the index, so syncs watch them.
    pub async fn reveal_receive_addresses_to(
        self: Arc<Self>,
        address_type: OnchainAddressType,
        index: u32,
    ) -> Result<(), OnchainWalletError> {
        self.reveal_receive_addresses_to_account(address_type, 0, index)
            .await
    }

    pub async fn reveal_receive_addresses_to_account(
        self: Arc<Self>,
        address_type: OnchainAddressType,
        account_index: u32,
        index: u32,
    ) -> Result<(), OnchainWalletError> {
        self.call("onchain wallet reveal addresses", move |wallet| {
            wallet.reveal_blocking(account(address_type, account_index), index)
        })
        .await
    }

    /// The primary address type first, then the monitored ones.
    pub async fn list_monitored_address_types(
        self: Arc<Self>,
    ) -> Result<Vec<OnchainAddressType>, OnchainWalletError> {
        self.call("onchain wallet list address types", |wallet| {
            wallet.with_state(|state| {
                let mut types = vec![state.primary];
                types.extend(state.monitored.iter().copied());
                Ok(types)
            })
        })
        .await
    }

    /// Loads another address type of account 0 from the store, or creates it. The next sync
    /// full scans a new one.
    pub async fn add_address_type_to_monitor(
        self: Arc<Self>,
        address_type: OnchainAddressType,
    ) -> Result<(), OnchainWalletError> {
        self.call("onchain wallet add address type", move |wallet| {
            wallet.add_address_type_blocking(address_type)
        })
        .await
    }

    /// Unloads an address type. Its stored data is kept.
    pub async fn remove_address_type_from_monitor(
        self: Arc<Self>,
        address_type: OnchainAddressType,
    ) -> Result<(), OnchainWalletError> {
        self.call("onchain wallet remove address type", move |wallet| {
            wallet.remove_address_type_blocking(address_type)
        })
        .await
    }

    /// Makes `address_type` the one new addresses and change come from, loading it when
    /// needed. The previous primary stays monitored.
    pub async fn set_primary_address_type(
        self: Arc<Self>,
        address_type: OnchainAddressType,
    ) -> Result<(), OnchainWalletError> {
        self.call("onchain wallet set primary address type", move |wallet| {
            wallet.set_primary_blocking(address_type)
        })
        .await
    }

    /// The xpub at `m/purpose'/coin_type'/account_index'`, for any account, loaded or not.
    pub async fn export_onchain_wallet_account_xpub(
        self: Arc<Self>,
        address_type: OnchainAddressType,
        account_index: u32,
    ) -> Result<String, OnchainWalletError> {
        self.call("onchain wallet export xpub", move |wallet| {
            wallet.with_state(|_| Ok(()))?;
            derive_account_xpub_string(&wallet.seed, wallet.network, address_type, account_index)
        })
        .await
    }

    /// Loads an account at index 1 or above. `xpub` must be the one this wallet exports for
    /// it. Loading an account that is loaded already succeeds.
    pub async fn add_onchain_wallet_account(
        self: Arc<Self>,
        address_type: OnchainAddressType,
        account_index: u32,
        xpub: String,
    ) -> Result<(), OnchainWalletError> {
        self.call("onchain wallet add account", move |wallet| {
            wallet.add_account_blocking(OnchainWalletAccountConfig {
                address_type,
                account_index,
                xpub,
            })
        })
        .await
    }

    /// Unloads an account at index 1 or above. Its stored data is kept.
    pub async fn remove_onchain_wallet_account(
        self: Arc<Self>,
        address_type: OnchainAddressType,
        account_index: u32,
    ) -> Result<(), OnchainWalletError> {
        self.call("onchain wallet remove account", move |wallet| {
            wallet.remove_account_blocking(account(address_type, account_index))
        })
        .await
    }

    /// The loaded accounts at index 1 and above.
    pub async fn list_onchain_wallet_accounts(
        self: Arc<Self>,
    ) -> Result<Vec<OnchainWalletAccount>, OnchainWalletError> {
        self.call("onchain wallet list accounts", |wallet| {
            wallet.with_state(|state| Ok(state.derived_accounts.clone()))
        })
        .await
    }

    /// Unspent outputs of all loaded accounts, unconfirmed ones included.
    pub async fn list_utxos(self: Arc<Self>) -> Result<Vec<OnchainWalletUtxo>, OnchainWalletError> {
        self.call("onchain wallet list utxos", Self::list_utxos_blocking)
            .await
    }

    /// Transactions of all loaded accounts: unconfirmed first, then newest block first.
    pub async fn list_transactions(
        self: Arc<Self>,
    ) -> Result<Vec<OnchainWalletTransaction>, OnchainWalletError> {
        self.call(
            "onchain wallet list transactions",
            Self::list_transactions_blocking,
        )
        .await
    }
}

/// Deletes the wallet store in the directory `storage_path`. The answer to `StoreCorrupt`:
/// delete, open a new wallet and run `full_scan`. Fails with `StoreInUse` while a wallet has
/// the store open, so `stop` that wallet first. Deleting a store that is not there succeeds.
#[uniffi::export(async_runtime = "tokio")]
pub async fn onchain_wallet_delete_store(storage_path: String) -> Result<(), OnchainWalletError> {
    blocking("onchain wallet delete store", move || {
        super::store::delete_store(&storage_path)
    })
    .await
}
