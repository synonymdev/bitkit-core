use std::str::FromStr;

use bdk_wallet::{KeychainKind, Wallet};
use bitcoin::absolute::LockTime;
use bitcoin::bip32::{ChildNumber, Xpub as ExtendedPubKey};
use bitcoin::{Transaction, TxIn, TxOut};

use crate::modules::onchain::implementation::wallet_over_scan;
use crate::modules::onchain::synced_wallet::{BlockTime, ScanResult};

use super::*;
use crate::modules::activity::Activity;
use crate::modules::onchain::implementation::WalletSetup;

const TEST_TPUB: &str = "tpubDC7jGaaSE66VDB6VhEDFYQSCAyugXmfnMnrMVyHNzW9wryyTxvha7TmfAHd7GRXrr2TaAn2HXn9T8ep4gyNX1bzGiieqcTUNcu2poyntrET";
const BARE_PUBKEY_DESCRIPTOR: &str =
    "pk(0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798)";

fn test_setup(account_index: u32) -> WalletSetup {
    let mut xpub = ExtendedPubKey::from_str(TEST_TPUB).unwrap();
    xpub.child_number = ChildNumber::from_hardened_idx(account_index).unwrap();
    resolve_wallet_setup(
        &xpub.to_string(),
        Some(OnchainNetwork::Regtest),
        Some(AccountType::NativeSegwit),
        None,
    )
    .unwrap()
}

fn wallet_with_received_output(setup: &WalletSetup, keychain: KeychainKind) -> SyncedWallet {
    let derivation_wallet = create_wallet(setup).unwrap();
    let address = match keychain {
        KeychainKind::External => derivation_wallet.get_address(BdkAddressIndex::Peek(0)),
        KeychainKind::Internal => derivation_wallet.get_internal_address(BdkAddressIndex::Peek(0)),
    }
    .unwrap();
    let transaction = Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn::default()],
        output: vec![TxOut {
            value: bitcoin::Amount::from_sat(25_000),
            script_pubkey: address.address.script_pubkey(),
        }],
    };
    let block_time = BlockTime {
        height: 100,
        timestamp: 1_700_000_000,
    };
    let mut last_index = [None, None];
    last_index[match keychain {
        KeychainKind::External => 0,
        KeychainKind::Internal => 1,
    }] = Some(0);
    // As in the database the 0.30 test filled: a transaction, its keychain's index and one
    // script, and no sync.
    let scan = ScanResult::for_test(1, vec![(transaction, Some(block_time))], None, last_index);
    wallet_over_scan(setup, scan).unwrap()
}

#[test]
fn transactions_changed_event_updates_receive_address_after_external_use() {
    let setup = test_setup(7);
    let initial_wallet = create_wallet(&setup).unwrap();
    let expected_initial_address = initial_wallet
        .get_address(BdkAddressIndex::Peek(0))
        .unwrap()
        .address
        .to_string();

    let initial_event = build_tx_changed_event(
        &initial_wallet,
        144,
        setup.account_type,
        "hardware-wallet",
        setup.network,
        &setup.base_path,
    );
    let WatcherEvent::TransactionsChanged {
        activities,
        transaction_details,
        balance,
        tx_count,
        block_height,
        account_type,
        next_unused_external_address,
    } = initial_event
    else {
        panic!("expected initial transaction event");
    };
    assert!(activities.is_empty());
    assert!(transaction_details.is_empty());
    assert_eq!(balance.total, 0);
    assert_eq!(tx_count, 0);
    assert_eq!(block_height, 144);
    assert_eq!(account_type, AccountType::NativeSegwit);
    assert_eq!(
        next_unused_external_address.address,
        expected_initial_address
    );
    assert_eq!(next_unused_external_address.path, "m/84'/1'/7'/0/0");
    assert_eq!(next_unused_external_address.transfers, 0);

    let updated_wallet = wallet_with_received_output(&setup, KeychainKind::External);
    let expected_updated_address = updated_wallet
        .get_address(BdkAddressIndex::Peek(1))
        .unwrap()
        .address
        .to_string();
    let updated_event = build_tx_changed_event(
        &updated_wallet,
        145,
        setup.account_type,
        "hardware-wallet",
        setup.network,
        &setup.base_path,
    );
    let WatcherEvent::TransactionsChanged {
        activities,
        transaction_details,
        balance,
        tx_count,
        block_height,
        account_type,
        next_unused_external_address,
    } = updated_event
    else {
        panic!("expected updated transaction event");
    };
    assert_eq!(activities.len(), 1);
    assert_eq!(transaction_details.len(), 1);
    assert_eq!(balance.total, 0);
    assert_eq!(tx_count, 1);
    assert_eq!(block_height, 145);
    assert_eq!(account_type, AccountType::NativeSegwit);
    assert_eq!(
        next_unused_external_address.address,
        expected_updated_address
    );
    assert_eq!(next_unused_external_address.path, "m/84'/1'/7'/0/1");
    assert_eq!(next_unused_external_address.transfers, 0);
    let Activity::Onchain(activity) = &activities[0] else {
        panic!("expected onchain activity");
    };
    assert_eq!(activity.wallet_id, "hardware-wallet");
    assert_eq!(activity.value, 25_000);
    assert_eq!(transaction_details[0].wallet_id, "hardware-wallet");
    assert_eq!(transaction_details[0].amount_sats, 25_000);
}

#[test]
fn change_use_does_not_advance_external_receive_address() {
    let setup = test_setup(0);
    let wallet = wallet_with_received_output(&setup, KeychainKind::Internal);

    let address = next_unused_external_address(&wallet, &setup.base_path).unwrap();

    assert_eq!(address.path, "m/84'/1'/0'/0/0");
    assert_eq!(address.transfers, 0);
}

#[test]
fn transactions_changed_event_reports_address_derivation_error() {
    let wallet = SyncedWallet::new(Arc::new(|| {
        Wallet::create_single(BARE_PUBKEY_DESCRIPTOR)
            .network(BdkNetwork::Regtest)
            .create_wallet_no_persist()
            .map_err(|e| e.to_string())
    }))
    .unwrap();

    let event = build_tx_changed_event(
        &wallet,
        144,
        AccountType::NativeSegwit,
        "hardware-wallet",
        BdkNetwork::Regtest,
        "m/84'/1'/0'",
    );

    let WatcherEvent::Error { message } = event else {
        panic!("expected watcher error event");
    };
    assert_eq!(
        message,
        "Wallet error: Failed to get last unused external address: Script doesn't have address form"
    );
}

// ============================================================================
// Abort guards: listener callbacks, the watcher thread and the registry lock
// ============================================================================

/// A listener that records every event it is handed.
#[derive(Default)]
struct RecordingListener {
    events: StdMutex<Vec<(String, WatcherEvent)>>,
    /// Whether the watcher id was still registered when each event arrived.
    registered: StdMutex<Vec<bool>>,
}

impl RecordingListener {
    fn events(&self) -> Vec<(String, WatcherEvent)> {
        self.events.lock().unwrap().clone()
    }
}

impl EventListener for RecordingListener {
    fn on_event(&self, watcher_id: String, event: WatcherEvent) {
        self.registered
            .lock()
            .unwrap()
            .push(registered_generation(&watcher_id).is_some());
        self.events.lock().unwrap().push((watcher_id, event));
    }
}

/// Stands in for a listener whose failure UniFFI reports to Rust, such as a
/// Kotlin exception: UniFFI's generated code panics on the calling thread.
struct PanickingListener;

impl EventListener for PanickingListener {
    fn on_event(&self, _watcher_id: String, _event: WatcherEvent) {
        panic!("foreign listener threw");
    }
}

/// Registers a watcher entry as `start_watcher` does and returns what the
/// watcher thread receives.
fn register_test_watcher(watcher_id: &str) -> (u64, watch::Receiver<bool>) {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let generation = WATCHER_GENERATION.fetch_add(1, Ordering::Relaxed);
    lock_watchers().insert(
        watcher_id.to_string(),
        WatcherHandle {
            shutdown_tx,
            generation,
        },
    );
    (generation, shutdown_rx)
}

fn registered_generation(watcher_id: &str) -> Option<u64> {
    lock_watchers().get(watcher_id).map(|h| h.generation)
}

#[test]
// `RecordingListener` reads the registry, which clears a poisoned lock.
#[serial_test::serial(watcher_registry)]
fn notify_listener_contains_a_panicking_listener() {
    notify_listener(
        &PanickingListener,
        "guard-notify",
        WatcherEvent::Reconnected,
    );

    // The thread is still usable and later listeners still get their events.
    let recording = RecordingListener::default();
    notify_listener(&recording, "guard-notify", WatcherEvent::Reconnected);
    let events = recording.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, "guard-notify");
    assert!(matches!(events[0].1, WatcherEvent::Reconnected));
}

#[test]
#[serial_test::serial(watcher_registry)]
fn watcher_thread_panic_before_init_reports_a_watcher_error_and_cleans_up() {
    let watcher_id = "guard-panic-before-init";
    let (generation, shutdown_rx) = register_test_watcher(watcher_id);
    let listener = RecordingListener::default();
    let (init_tx, mut init_rx) = oneshot::channel();

    run_watcher_thread(
        watcher_id,
        generation,
        &shutdown_rx,
        &listener,
        init_tx,
        |_init| panic!("startup blew up"),
    );

    match init_rx.try_recv() {
        Ok(Err(AccountInfoError::WatcherError { error_details })) => assert_eq!(
            error_details,
            "Watcher thread panicked during startup: startup blew up"
        ),
        other => panic!("expected a WatcherError, got {other:?}"),
    }
    assert!(listener.events().is_empty());
    assert_eq!(registered_generation(watcher_id), None);
}

#[test]
#[serial_test::serial(watcher_registry)]
fn watcher_thread_panic_after_init_tells_the_listener_and_cleans_up() {
    let watcher_id = "guard-panic-after-init";
    let (generation, shutdown_rx) = register_test_watcher(watcher_id);
    let listener = RecordingListener::default();
    let (init_tx, mut init_rx) = oneshot::channel();

    run_watcher_thread(
        watcher_id,
        generation,
        &shutdown_rx,
        &listener,
        init_tx,
        |init| {
            init.report(Ok(()));
            panic!("loop blew up");
        },
    );

    assert!(matches!(init_rx.try_recv(), Ok(Ok(()))));
    let events = listener.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, watcher_id);
    let WatcherEvent::Error { message } = &events[0].1 else {
        panic!("expected an error event, got {:?}", events[0].1);
    };
    assert_eq!(message, "Watcher thread panicked and stopped: loop blew up");
    // Freed before the event, so the listener could restart the watcher from it.
    assert_eq!(*listener.registered.lock().unwrap(), vec![false]);
    assert_eq!(registered_generation(watcher_id), None);
    // The apps stop the watcher before forgetting a wallet or switching servers;
    // that stop must not fail because the panic already freed the ID.
    assert!(stop_watcher(watcher_id).is_ok());
    assert!(stop_watcher(watcher_id).is_ok());
}

/// A stop that lands after the thread read the shutdown flag still removed the
/// entry first; the thread must not report a panic for a watcher already stopped.
#[test]
#[serial_test::serial(watcher_registry)]
fn watcher_thread_panic_racing_a_stop_sends_no_event() {
    let watcher_id = "guard-panic-racing-stop";
    let (generation, shutdown_rx) = register_test_watcher(watcher_id);
    let listener = RecordingListener::default();
    let (init_tx, _init_rx) = oneshot::channel();

    run_watcher_thread(
        watcher_id,
        generation,
        &shutdown_rx,
        &listener,
        init_tx,
        |init| {
            init.report(Ok(()));
            // The entry goes away without the flag being seen, as when
            // `stop_watcher` lands between the flag check and the removal.
            lock_watchers().remove(watcher_id);
            panic!("loop blew up");
        },
    );

    assert!(listener.events().is_empty());
}

#[test]
#[serial_test::serial(watcher_registry)]
fn watcher_thread_panic_after_init_survives_a_panicking_listener() {
    let watcher_id = "guard-panic-after-init-bad-listener";
    let (generation, shutdown_rx) = register_test_watcher(watcher_id);
    let (init_tx, mut init_rx) = oneshot::channel();

    run_watcher_thread(
        watcher_id,
        generation,
        &shutdown_rx,
        &PanickingListener,
        init_tx,
        |init| {
            init.report(Ok(()));
            panic!("loop blew up");
        },
    );

    assert!(matches!(init_rx.try_recv(), Ok(Ok(()))));
    assert_eq!(registered_generation(watcher_id), None);
}

#[test]
#[serial_test::serial(watcher_registry)]
fn watcher_thread_panic_after_stop_sends_no_event() {
    let watcher_id = "guard-panic-after-stop";
    let (generation, shutdown_rx) = register_test_watcher(watcher_id);
    let listener = RecordingListener::default();
    let (init_tx, _init_rx) = oneshot::channel();

    // `stop_watcher` removes the entry and signals shutdown.
    stop_watcher(watcher_id).unwrap();
    run_watcher_thread(
        watcher_id,
        generation,
        &shutdown_rx,
        &listener,
        init_tx,
        |init| {
            init.report(Ok(()));
            panic!("loop blew up");
        },
    );

    assert!(listener.events().is_empty());
}

#[test]
#[serial_test::serial(watcher_registry)]
fn watcher_thread_panic_leaves_a_newer_watcher_with_the_same_id() {
    let watcher_id = "guard-panic-newer-generation";
    let (old_generation, old_shutdown_rx) = register_test_watcher(watcher_id);
    // A restart under the same id replaces the entry before the old thread ends.
    let (new_generation, _new_shutdown_rx) = register_test_watcher(watcher_id);
    let (init_tx, _init_rx) = oneshot::channel();

    run_watcher_thread(
        watcher_id,
        old_generation,
        &old_shutdown_rx,
        &RecordingListener::default(),
        init_tx,
        |_init| panic!("old thread blew up"),
    );

    assert_eq!(registered_generation(watcher_id), Some(new_generation));
    stop_watcher(watcher_id).unwrap();
}

#[test]
#[serial_test::serial(watcher_registry)]
fn watcher_thread_without_a_panic_reports_what_the_body_reported() {
    let watcher_id = "guard-no-panic";
    let (generation, shutdown_rx) = register_test_watcher(watcher_id);
    let listener = RecordingListener::default();
    let (init_tx, mut init_rx) = oneshot::channel();

    run_watcher_thread(
        watcher_id,
        generation,
        &shutdown_rx,
        &listener,
        init_tx,
        |init| {
            init.report(Err(AccountInfoError::ElectrumError {
                error_details: "no server".to_string(),
            }));
            // Only the first report counts.
            init.report(Ok(()));
        },
    );

    assert!(matches!(
        init_rx.try_recv(),
        Ok(Err(AccountInfoError::ElectrumError { .. }))
    ));
    assert!(listener.events().is_empty());
    assert_eq!(registered_generation(watcher_id), None);
}

#[test]
#[serial_test::serial(watcher_registry)]
fn watcher_registry_recovers_from_a_poisoned_lock() {
    // Register before poisoning, so `stop_watcher` is the first to take the
    // poisoned lock. Every test that locks the registry is serialized on
    // `watcher_registry`, so none can clear the poison in between.
    let (_, shutdown_rx) = register_test_watcher("guard-poisoned-stop");
    let _ = std::thread::spawn(|| {
        let _guard = get_watchers().lock();
        panic!("poison the watcher registry");
    })
    .join();
    assert!(get_watchers().is_poisoned());

    // Start, stop and cleanup paths all go through `lock_watchers`.
    stop_watcher("guard-poisoned-stop").unwrap();
    assert_eq!(registered_generation("guard-poisoned-stop"), None);
    assert!(*shutdown_rx.borrow());
    let (generation, _shutdown_rx) = register_test_watcher("guard-poisoned");
    remove_watcher_if_generation("guard-poisoned", generation);
    assert_eq!(registered_generation("guard-poisoned"), None);
}

/// A local Electrum URL nothing listens on, so connecting fails at once.
fn refused_electrum_url() -> String {
    // Port 1 (tcpmux) is reserved; nothing listens on it on macOS or the Linux
    // CI runners, so loopback refuses it at once. A port picked from
    // `bind(":0")` and dropped could be taken by a parallel mock server.
    "tcp://127.0.0.1:1".to_string()
}

#[tokio::test]
#[serial_test::serial(watcher_registry)]
async fn start_watcher_reports_a_startup_failure_and_frees_the_id() {
    let watcher_id = "guard-start-refused";
    let mut xpub = ExtendedPubKey::from_str(TEST_TPUB).unwrap();
    xpub.child_number = ChildNumber::from_hardened_idx(3).unwrap();
    let params = WatcherParams {
        watcher_id: watcher_id.to_string(),
        wallet_id: "guard-wallet".to_string(),
        extended_key: xpub.to_string(),
        electrum_url: refused_electrum_url(),
        network: Some(OnchainNetwork::Regtest),
        account_type: Some(AccountType::NativeSegwit),
        gap_limit: None,
    };
    let listener = Arc::new(RecordingListener::default());

    let result = tokio::time::timeout(
        Duration::from_secs(60),
        start_watcher(params, listener.clone()),
    )
    .await
    .expect("start_watcher returns");

    assert!(
        matches!(result, Err(AccountInfoError::ElectrumError { .. })),
        "unexpected result: {result:?}"
    );
    assert!(listener.events().is_empty());
    assert_eq!(registered_generation(watcher_id), None);

    // The caller removes the entry too, so wait for the worker thread to end
    // (it drops its listener last): its own cleanup locks the registry and
    // must not run during a later test.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while Arc::strong_count(&listener) > 1 {
        assert!(
            std::time::Instant::now() < deadline,
            "watcher thread still running"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
