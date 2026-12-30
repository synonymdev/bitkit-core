use std::sync::atomic::Ordering;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::time::Duration;

use bitcoin::Network;

use super::super::errors::OnchainWalletError;
use super::super::store::STORE_FILE_NAME;
use super::super::types::*;
use super::super::wallet::OnchainWallet;
use super::support::*;

use OnchainAddressType::{Legacy, NativeSegwit, NestedSegwit, Taproot};

const WAIT: Duration = Duration::from_secs(20);

/// Makes the next scan call stop inside the "network". Returns what tells that it started and
/// what lets it go on.
fn pause_next_call(chain: &FakeChain) -> (Receiver<()>, SyncSender<()>) {
    let (started_tx, started_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    *chain.pause.lock().unwrap() = Some((started_tx, release_rx));
    (started_rx, release_tx)
}

async fn wait_for(started: Receiver<()>) {
    tokio::task::spawn_blocking(move || started.recv_timeout(WAIT).unwrap())
        .await
        .unwrap();
}

async fn balance(wallet: &Arc<OnchainWallet>) -> OnchainWalletBalance {
    wallet.clone().balance().await.unwrap()
}

fn kinds(result: &OnchainSyncResult) -> Vec<OnchainSyncKind> {
    result.synced_accounts.iter().map(|a| a.kind).collect()
}

#[tokio::test]
async fn a_sync_after_opening_says_which_blocks_the_wallet_knows() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    let confirmed = chain.receive_confirmed(&address, 70_000);
    let height = chain.confirmed_height(confirmed).unwrap();
    chain.receive(&address, 30_000);
    wallet.clone().sync().await.unwrap();
    assert!(chain.known_blocks.lock().unwrap().is_empty());
    wallet.clone().stop().await.unwrap();

    let wallet = open(dir.path(), &chain);
    wallet.clone().sync().await.unwrap();
    assert_eq!(*chain.known_blocks.lock().unwrap(), [(confirmed, height)]);
}

#[tokio::test]
async fn the_server_code_is_told_when_a_sync_is_no_longer_wanted() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let wanted = || {
        let wanted = chain.sync_wanted.lock().unwrap().clone().unwrap();
        wanted()
    };
    wallet.clone().sync().await.unwrap();
    assert!(wanted());
    let other = "tcp://other.example.com:50001".to_string();
    wallet.clone().set_electrum_server(other).await.unwrap();
    assert!(!wanted());
    wallet.clone().sync().await.unwrap();
    assert!(wanted());
    wallet.clone().stop().await.unwrap();
    assert!(!wanted());
}

#[tokio::test]
async fn opening_makes_no_network_call_and_reads_everything_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    assert_eq!(chain.connects.load(Ordering::SeqCst), 0);
    assert_eq!(balance(&wallet).await, OnchainWalletBalance::default());
    let status = wallet.clone().status().await.unwrap();
    assert_eq!((status.tip_height, status.latest_sync_timestamp), (0, None));
    assert_eq!(status.electrum_url, SERVER);

    let first = wallet.clone().new_address_info().await.unwrap();
    assert_eq!(first.index, 0);
    assert_eq!(first.keychain, OnchainKeychainKind::External);
    let second = wallet.clone().new_address().await.unwrap();
    let confirmed = chain.receive_confirmed(&first.address, 70_000);
    let pending = chain.receive(&second, 30_000);
    let result = wallet.clone().sync().await.unwrap();
    assert_eq!(result.tip_height, 1);
    assert!(!result.joined);
    assert_eq!(chain.connects.load(Ordering::SeqCst), 1);
    let synced = balance(&wallet).await;
    assert_eq!(
        (
            synced.total_sats,
            synced.confirmed_sats,
            synced.untrusted_pending_sats,
            synced.spendable_sats
        ),
        (100_000, 70_000, 30_000, 70_000)
    );
    wallet.clone().stop().await.unwrap();

    // A server that cannot be reached: nothing below needs it.
    let offline = FakeChain::new();
    *offline.connect_failure.lock().unwrap() = Some(OnchainWalletError::Connection {
        reason: "unreachable".into(),
    });
    let wallet = open(dir.path(), &offline);
    assert_eq!(balance(&wallet).await, synced);
    let status = wallet.clone().status().await.unwrap();
    assert_eq!(status.tip_height, 1);
    assert!(status.latest_sync_timestamp.is_some());

    let transactions = wallet.clone().list_transactions().await.unwrap();
    assert_eq!(transactions.len(), 2);
    assert_eq!(transactions[0].txid, pending.to_string());
    assert!(!transactions[0].is_confirmed);
    assert_eq!(transactions[0].amount_sats, 30_000);
    assert_eq!(transactions[0].last_seen, Some(chain.first_sync_time));
    assert_eq!(transactions[1].txid, confirmed.to_string());
    assert_eq!(transactions[1].confirmation_height, Some(1));
    assert_eq!(transactions[1].confirmation_time, Some(1_700_000_001));
    assert_eq!(transactions[1].amount_sats, 70_000);
    assert_eq!(transactions[1].fee_sats, None);

    let mut utxos = wallet.clone().list_utxos().await.unwrap();
    utxos.sort_by_key(|utxo| utxo.derivation_index);
    assert_eq!(utxos.len(), 2);
    assert_eq!(utxos[0].address.as_deref(), Some(first.address.as_str()));
    assert_eq!((utxos[0].value_sats, utxos[0].is_confirmed), (70_000, true));
    assert_eq!(
        utxos[0].account,
        OnchainWalletAccount {
            address_type: NativeSegwit,
            account_index: 0
        }
    );
    assert_eq!(
        (utxos[1].value_sats, utxos[1].confirmation_height),
        (30_000, None)
    );

    // The address index continues where the last session stopped.
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 2);
    assert_eq!(offline.connects.load(Ordering::SeqCst), 0);

    assert_eq!(
        wallet.clone().sync().await,
        Err(OnchainWalletError::Connection {
            reason: "unreachable".into()
        })
    );
    assert_eq!(balance(&wallet).await, synced);
}

#[tokio::test]
async fn untrusted_pending_counts_as_spendable_only_when_configured() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let mut config = config(NativeSegwit);
    config.include_untrusted_pending_in_spendable = true;
    let wallet = open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, config).unwrap();
    let address = wallet.clone().new_address().await.unwrap();
    chain.receive(&address, 30_000);
    wallet.clone().sync().await.unwrap();
    let balance = balance(&wallet).await;
    assert_eq!(
        (balance.total_sats, balance.spendable_sats),
        (30_000, 30_000)
    );
    assert_eq!(
        wallet
            .clone()
            .get_balance_for_address_type(NativeSegwit)
            .await
            .unwrap(),
        OnchainAddressTypeBalance {
            total_sats: 30_000,
            spendable_sats: 30_000
        }
    );
}

#[tokio::test]
async fn a_revealed_address_is_stored_before_it_is_returned() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 0);

    // The write fails: no address is handed out.
    let store = wallet.store_for_test();
    store.fail_writes(true);
    assert!(matches!(
        wallet.clone().new_address_info().await,
        Err(OnchainWalletError::Persistence { .. })
    ));
    assert!(matches!(
        wallet
            .clone()
            .reveal_receive_addresses_to(NativeSegwit, 5)
            .await,
        Err(OnchainWalletError::Persistence { .. })
    ));
    store.fail_writes(false);
    drop(store);

    // The staged indexes go out with the next write, so no index is given twice.
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 6);
    wallet.stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 7);

    wallet
        .clone()
        .reveal_receive_addresses_to(NativeSegwit, 20)
        .await
        .unwrap();
    wallet.clone().stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 21);
}

#[tokio::test]
async fn the_first_sync_full_scans_and_later_ones_are_incremental() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    // Funds at an address the wallet never revealed, as after a restore.
    let unrevealed = wallet
        .clone()
        .address_info_for_type_at_index(NativeSegwit, OnchainKeychainKind::External, 12)
        .await
        .unwrap();
    chain.receive_confirmed(&unrevealed.address, 5_000);

    let first = wallet.clone().sync().await.unwrap();
    assert_eq!(kinds(&first), vec![OnchainSyncKind::FullScan]);
    assert_eq!(chain.calls(), vec![Call::FullScan { stop_gap: 20 }]);
    assert_eq!(balance(&wallet).await.confirmed_sats, 5_000);
    // The scan revealed up to the used address.
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 13);

    let second = wallet.clone().sync().await.unwrap();
    assert_eq!(kinds(&second), vec![OnchainSyncKind::Incremental]);

    // The full scan is remembered across restarts.
    wallet.clone().stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    wallet.clone().sync().await.unwrap();
    let forced = wallet.clone().full_scan(Some(50)).await.unwrap();
    assert_eq!(kinds(&forced), vec![OnchainSyncKind::FullScan]);
    assert_eq!(
        chain.calls(),
        vec![
            Call::FullScan { stop_gap: 20 },
            Call::Incremental,
            Call::Incremental,
            Call::FullScan { stop_gap: 50 }
        ]
    );
    for stop_gap in [0, 1001] {
        assert!(matches!(
            wallet.clone().full_scan(Some(stop_gap)).await,
            Err(OnchainWalletError::InvalidInput { .. })
        ));
    }
}

#[tokio::test]
async fn a_failed_first_scan_is_repeated_as_a_full_scan() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    chain
        .failures
        .lock()
        .unwrap()
        .push(Some(OnchainWalletError::Timeout));
    assert_eq!(
        wallet.clone().sync().await,
        Err(OnchainWalletError::Timeout)
    );
    // The connection is opened again after a timeout.
    wallet.clone().sync().await.unwrap();
    assert_eq!(chain.connects.load(Ordering::SeqCst), 2);
    assert_eq!(
        chain.calls(),
        vec![
            Call::FullScan { stop_gap: 20 },
            Call::FullScan { stop_gap: 20 }
        ]
    );
}

#[tokio::test]
async fn accounts_synced_before_a_failure_are_applied() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let mut config = config(NativeSegwit);
    config.address_types_to_monitor = vec![Legacy];
    let wallet = open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, config).unwrap();
    let legacy = wallet.clone().new_address_for_type(Legacy).await.unwrap();
    let segwit = wallet.clone().new_address().await.unwrap();
    chain.receive_confirmed(&legacy, 1_000);
    chain.receive_confirmed(&segwit, 2_000);

    // Accounts sync in a fixed order: Legacy first. The second call fails.
    *chain.failures.lock().unwrap() = vec![
        None,
        Some(OnchainWalletError::SyncFailed {
            reason: "bad answer".into(),
        }),
    ];
    assert_eq!(
        wallet.clone().sync().await,
        Err(OnchainWalletError::SyncFailed {
            reason: "bad answer".into()
        })
    );
    assert_eq!(balance(&wallet).await.total_sats, 1_000);
    // A protocol error keeps the connection.
    let result = wallet.clone().sync().await.unwrap();
    assert_eq!(chain.connects.load(Ordering::SeqCst), 1);
    assert_eq!(
        kinds(&result),
        vec![OnchainSyncKind::Incremental, OnchainSyncKind::FullScan]
    );
    assert_eq!(balance(&wallet).await.total_sats, 3_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reads_and_new_addresses_do_not_wait_for_a_sync() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let (started, release) = pause_next_call(&chain);
    let sync = tokio::spawn(wallet.clone().sync());
    wait_for(started).await;

    // The sync sits in its network call. None of these may block on it.
    let reads = async {
        balance(&wallet).await;
        wallet.clone().list_transactions().await.unwrap();
        wallet.clone().list_utxos().await.unwrap();
        wallet.clone().status().await.unwrap();
        wallet.clone().new_address_info().await.unwrap()
    };
    let address = tokio::time::timeout(WAIT, reads)
        .await
        .expect("reads waited for the sync");
    assert_eq!(address.index, 0);

    release.send(()).unwrap();
    sync.await.unwrap().unwrap();
    // The address revealed during the sync survives the sync's result.
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sync_started_during_another_joins_it() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let (started, release) = pause_next_call(&chain);
    let first = tokio::spawn(wallet.clone().sync());
    wait_for(started).await;
    let second = tokio::spawn(wallet.clone().sync());
    let scan = tokio::spawn(wallet.clone().full_scan(None));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(chain.calls().len(), 1);

    release.send(()).unwrap();
    let first = first.await.unwrap().unwrap();
    let second = second.await.unwrap().unwrap();
    let scan = scan.await.unwrap().unwrap();
    assert!(!first.joined);
    assert!(second.joined);
    assert_eq!(second.synced_accounts, first.synced_accounts);
    // A full scan never joins: it was asked for by name.
    assert!(!scan.joined);
    assert_eq!(
        chain.calls(),
        vec![
            Call::FullScan { stop_gap: 20 },
            Call::FullScan { stop_gap: 20 }
        ]
    );
    // A sync started after the others finished runs on its own.
    assert!(!wallet.clone().sync().await.unwrap().joined);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sync_does_not_join_a_failed_one() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    chain
        .failures
        .lock()
        .unwrap()
        .push(Some(OnchainWalletError::Timeout));
    let (started, release) = pause_next_call(&chain);
    let first = tokio::spawn(wallet.clone().sync());
    wait_for(started).await;
    let second = tokio::spawn(wallet.clone().sync());
    tokio::time::sleep(Duration::from_millis(100)).await;
    release.send(()).unwrap();
    assert_eq!(first.await.unwrap(), Err(OnchainWalletError::Timeout));
    assert!(!second.await.unwrap().unwrap().joined);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_result_from_the_old_server_is_not_applied() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    chain.receive_confirmed(&address, 9_000);

    let (started, release) = pause_next_call(&chain);
    let sync = tokio::spawn(wallet.clone().sync());
    wait_for(started).await;
    wallet
        .clone()
        .set_electrum_server("ssl://other.example:50002".into())
        .await
        .unwrap();
    let waiting = tokio::spawn(wallet.clone().sync());
    tokio::time::sleep(Duration::from_millis(100)).await;
    release.send(()).unwrap();

    assert_eq!(sync.await.unwrap(), Err(OnchainWalletError::SyncSuperseded));
    // The sync that waited runs on the new server instead of joining.
    let waited = waiting.await.unwrap().unwrap();
    assert!(!waited.joined);
    assert_eq!(chain.connects.load(Ordering::SeqCst), 2);
    assert_eq!(balance(&wallet).await.total_sats, 9_000);
    assert_eq!(
        wallet.clone().status().await.unwrap().electrum_url,
        "ssl://other.example:50002"
    );
}

#[tokio::test]
async fn a_server_change_reconnects_and_a_bad_url_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    wallet.clone().sync().await.unwrap();
    for url in [
        "",
        "http://host:50001",
        "host",
        "tcp://host:port",
        "tcp://:50001",
        "a b:1",
    ] {
        assert_eq!(
            wallet.clone().set_electrum_server(url.into()).await,
            Err(OnchainWalletError::InvalidServerUrl),
            "{url}"
        );
    }
    // The same URL keeps the connection.
    wallet
        .clone()
        .set_electrum_server(format!(" {SERVER} "))
        .await
        .unwrap();
    wallet.clone().sync().await.unwrap();
    assert_eq!(chain.connects.load(Ordering::SeqCst), 1);
    wallet
        .clone()
        .set_electrum_server("127.0.0.1:50001".into())
        .await
        .unwrap();
    wallet.clone().sync().await.unwrap();
    assert_eq!(chain.connects.load(Ordering::SeqCst), 2);

    assert_eq!(
        open_with_url(dir.path(), "nonsense").err(),
        Some(OnchainWalletError::InvalidServerUrl)
    );
}

fn open_with_url(dir: &std::path::Path, url: &str) -> Result<OnchainWallet, OnchainWalletError> {
    OnchainWallet::open_with_seed(
        seed(MNEMONIC, None),
        Network::Regtest,
        config(NativeSegwit),
        url.to_string(),
        dir.join("other").to_str().unwrap().to_string(),
        FakeChain::new().connector(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_result_for_an_account_reloaded_during_the_sync_is_not_applied() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let mut config = config(NativeSegwit);
    config.address_types_to_monitor = vec![Taproot];
    let wallet = open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, config).unwrap();
    let taproot = wallet.clone().new_address_for_type(Taproot).await.unwrap();
    chain.receive_confirmed(&taproot, 4_000);

    let (started, release) = pause_next_call(&chain);
    let sync = tokio::spawn(wallet.clone().sync());
    wait_for(started).await;
    wallet
        .clone()
        .remove_address_type_from_monitor(Taproot)
        .await
        .unwrap();
    wallet
        .clone()
        .add_address_type_to_monitor(Taproot)
        .await
        .unwrap();
    release.send(()).unwrap();

    assert_eq!(sync.await.unwrap(), Err(OnchainWalletError::SyncSuperseded));
    assert_eq!(
        wallet
            .clone()
            .get_balance_for_address_type(Taproot)
            .await
            .unwrap()
            .total_sats,
        0
    );
    // The account that did not change was applied; the reloaded one syncs next time.
    let next = wallet.clone().sync().await.unwrap();
    assert_eq!(
        kinds(&next),
        vec![OnchainSyncKind::Incremental, OnchainSyncKind::FullScan]
    );
    assert_eq!(
        wallet
            .clone()
            .get_balance_for_address_type(Taproot)
            .await
            .unwrap()
            .total_sats,
        4_000
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopping_during_a_sync_drops_its_result_and_frees_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let (started, release) = pause_next_call(&chain);
    let sync = tokio::spawn(wallet.clone().sync());
    wait_for(started).await;
    wallet.clone().stop().await.unwrap();
    // The store is free although the old wallet object and its sync are still alive.
    let reopened = open(dir.path(), &chain);
    release.send(()).unwrap();
    assert_eq!(sync.await.unwrap(), Err(OnchainWalletError::WalletStopped));

    assert_eq!(
        wallet.clone().balance().await,
        Err(OnchainWalletError::WalletStopped)
    );
    assert_eq!(
        wallet.clone().new_address().await,
        Err(OnchainWalletError::WalletStopped)
    );
    assert_eq!(
        wallet.clone().sync().await,
        Err(OnchainWalletError::WalletStopped)
    );
    assert_eq!(
        wallet.clone().set_electrum_server(SERVER.into()).await,
        Err(OnchainWalletError::WalletStopped)
    );
    assert_eq!(
        wallet
            .clone()
            .export_onchain_wallet_account_xpub(NativeSegwit, 1)
            .await,
        Err(OnchainWalletError::WalletStopped)
    );
    // Stopping twice is fine.
    wallet.stop().await.unwrap();
    reopened.sync().await.unwrap();
}

#[tokio::test]
async fn a_second_wallet_on_the_same_store_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    assert_eq!(
        open_with(
            dir.path(),
            &chain,
            MNEMONIC,
            Network::Regtest,
            config(NativeSegwit)
        )
        .err(),
        Some(OnchainWalletError::StoreInUse)
    );
    drop(wallet);
    open(dir.path(), &chain);
}

#[tokio::test]
async fn a_store_of_another_wallet_is_never_mixed_in() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    chain.receive_confirmed(&address, 8_000);
    wallet.clone().sync().await.unwrap();
    wallet.stop().await.unwrap();

    assert_eq!(
        open_with(
            dir.path(),
            &chain,
            OTHER_MNEMONIC,
            Network::Regtest,
            config(NativeSegwit)
        )
        .err(),
        Some(OnchainWalletError::SeedMismatch)
    );
    assert_eq!(
        open_with(
            dir.path(),
            &chain,
            MNEMONIC,
            Network::Testnet,
            config(NativeSegwit)
        )
        .err(),
        Some(OnchainWalletError::NetworkMismatch)
    );
    // The same mnemonic with a passphrase is another wallet.
    let with_passphrase = OnchainWallet::open_with_seed(
        seed(MNEMONIC, Some("TREZOR")),
        Network::Regtest,
        config(NativeSegwit),
        SERVER.to_string(),
        dir.path().to_str().unwrap().to_string(),
        chain.connector(),
    );
    assert_eq!(
        with_passphrase.err(),
        Some(OnchainWalletError::SeedMismatch)
    );

    // The right wallet still opens with its balance.
    let wallet = open(dir.path(), &chain);
    assert_eq!(balance(&wallet).await.total_sats, 8_000);
}

#[tokio::test]
async fn stored_descriptors_of_another_seed_are_caught_without_the_metadata() {
    // The metadata row is the first check. This removes it, so BDK's own comparison of the
    // stored descriptor is what refuses the wallet.
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let store = wallet.store_for_test();
    let other = seed(OTHER_MNEMONIC, None).seed_id().unwrap();
    store.execute_for_test(&format!("UPDATE wallet_meta SET seed_id = '{other}'"));
    drop(store);
    wallet.stop().await.unwrap();
    assert_eq!(
        open_with(
            dir.path(),
            &chain,
            OTHER_MNEMONIC,
            Network::Regtest,
            config(NativeSegwit)
        )
        .err(),
        Some(OnchainWalletError::SeedMismatch)
    );
}

#[tokio::test]
async fn a_corrupt_store_gives_a_typed_error_and_recovers_by_delete_and_full_scan() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    chain.receive_confirmed(&address, 6_000);
    wallet.clone().sync().await.unwrap();
    let store = wallet.store_for_test();
    store.execute_for_test("UPDATE changesets SET data = substr(data, 1, length(data) / 2)");
    drop(store);
    wallet.stop().await.unwrap();

    assert!(matches!(
        open_with(
            dir.path(),
            &chain,
            MNEMONIC,
            Network::Regtest,
            config(NativeSegwit)
        )
        .err(),
        Some(OnchainWalletError::StoreCorrupt { .. })
    ));
    super::super::wallet::onchain_wallet_delete_store(dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let wallet = open(dir.path(), &chain);
    assert_eq!(balance(&wallet).await.total_sats, 0);
    wallet.clone().full_scan(None).await.unwrap();
    assert_eq!(balance(&wallet).await.total_sats, 6_000);
}

#[tokio::test]
async fn a_change_set_without_its_descriptor_is_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    wallet.clone().new_address().await.unwrap();
    let store = wallet.store_for_test();
    // Keep the address index row, lose the row that names the wallet.
    store.execute_for_test("DELETE FROM changesets WHERE id = (SELECT MIN(id) FROM changesets)");
    drop(store);
    wallet.stop().await.unwrap();
    assert!(matches!(
        open_with(
            dir.path(),
            &chain,
            MNEMONIC,
            Network::Regtest,
            config(NativeSegwit)
        )
        .err(),
        Some(OnchainWalletError::StoreCorrupt { .. })
    ));
}

#[tokio::test]
async fn the_store_holds_no_secret() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let mut config = config(NativeSegwit);
    config.address_types_to_monitor = vec![Legacy, NestedSegwit, Taproot];
    let wallet = open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, config).unwrap();
    let xpub = wallet
        .clone()
        .export_onchain_wallet_account_xpub(NativeSegwit, 1)
        .await
        .unwrap();
    wallet
        .clone()
        .add_onchain_wallet_account(NativeSegwit, 1, xpub)
        .await
        .unwrap();
    let address = wallet.clone().new_address().await.unwrap();
    chain.receive_confirmed(&address, 1_000);
    wallet.clone().sync().await.unwrap();
    wallet.stop().await.unwrap();

    let seed_hex = hex::encode(bip39::Mnemonic::parse(MNEMONIC).unwrap().to_seed(""));
    let mut checked = 0;
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let path = entry.unwrap().path();
        assert!(path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with(STORE_FILE_NAME));
        let bytes = std::fs::read(&path).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        for secret in ["prv", "abandon", &seed_hex, &seed_hex[..32]] {
            assert!(!text.contains(secret), "{secret} in {path:?}");
        }
        checked += 1;
    }
    assert!(checked >= 1);
}

#[tokio::test]
async fn address_types_are_added_removed_and_made_primary() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let mut config = config(NativeSegwit);
    // The primary and a duplicate in the list are ignored.
    config.address_types_to_monitor = vec![NativeSegwit, Legacy, Legacy];
    let wallet = open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, config).unwrap();
    let types = || async { wallet.clone().list_monitored_address_types().await.unwrap() };
    assert_eq!(types().await, vec![NativeSegwit, Legacy]);

    assert_eq!(
        wallet
            .clone()
            .add_address_type_to_monitor(NativeSegwit)
            .await,
        Err(OnchainWalletError::AddressTypeIsPrimary)
    );
    assert_eq!(
        wallet.clone().add_address_type_to_monitor(Legacy).await,
        Err(OnchainWalletError::AddressTypeAlreadyMonitored)
    );
    assert_eq!(
        wallet
            .clone()
            .remove_address_type_from_monitor(NativeSegwit)
            .await,
        Err(OnchainWalletError::AddressTypeIsPrimary)
    );
    assert_eq!(
        wallet
            .clone()
            .remove_address_type_from_monitor(Taproot)
            .await,
        Err(OnchainWalletError::AddressTypeNotMonitored)
    );
    for result in [
        wallet.clone().new_address_for_type(Taproot).await.err(),
        wallet
            .clone()
            .get_balance_for_address_type(Taproot)
            .await
            .err(),
        wallet
            .clone()
            .reveal_receive_addresses_to(Taproot, 3)
            .await
            .err(),
        wallet
            .clone()
            .address_info_for_type_at_index(Taproot, OnchainKeychainKind::External, 0)
            .await
            .err(),
    ] {
        assert_eq!(result, Some(OnchainWalletError::AccountNotRegistered));
    }

    wallet
        .clone()
        .add_address_type_to_monitor(Taproot)
        .await
        .unwrap();
    let taproot = wallet.clone().new_address_for_type(Taproot).await.unwrap();
    assert!(taproot.starts_with("bcrt1p"));
    let legacy = wallet.clone().new_address_for_type(Legacy).await.unwrap();
    chain.receive_confirmed(&taproot, 3_000);
    chain.receive_confirmed(&legacy, 2_000);
    wallet.clone().sync().await.unwrap();
    assert_eq!(balance(&wallet).await.total_sats, 5_000);
    assert_eq!(
        wallet
            .clone()
            .get_balance_for_address_type(Taproot)
            .await
            .unwrap()
            .total_sats,
        3_000
    );
    assert_eq!(
        wallet
            .clone()
            .get_balance_for_address_type(NativeSegwit)
            .await
            .unwrap()
            .total_sats,
        0
    );

    // New addresses come from the primary type.
    wallet
        .clone()
        .set_primary_address_type(Taproot)
        .await
        .unwrap();
    wallet
        .clone()
        .set_primary_address_type(Taproot)
        .await
        .unwrap();
    assert_eq!(types().await, vec![Taproot, Legacy, NativeSegwit]);
    assert!(wallet
        .clone()
        .new_address()
        .await
        .unwrap()
        .starts_with("bcrt1p"));
    // A primary that was not loaded is loaded.
    wallet
        .clone()
        .set_primary_address_type(NestedSegwit)
        .await
        .unwrap();
    assert_eq!(
        types().await,
        vec![NestedSegwit, Legacy, NativeSegwit, Taproot]
    );
    assert!(wallet.clone().new_address().await.unwrap().starts_with('2'));

    // Removing a type hides its funds; adding it back needs no new scan to show them.
    wallet
        .clone()
        .remove_address_type_from_monitor(Taproot)
        .await
        .unwrap();
    assert_eq!(balance(&wallet).await.total_sats, 2_000);
    wallet
        .clone()
        .add_address_type_to_monitor(Taproot)
        .await
        .unwrap();
    assert_eq!(balance(&wallet).await.total_sats, 5_000);
    let calls_before = chain.calls().len();
    let result = wallet.clone().sync().await.unwrap();
    assert_eq!(
        kinds(&result),
        vec![
            OnchainSyncKind::Incremental,
            OnchainSyncKind::FullScan,
            OnchainSyncKind::Incremental,
            OnchainSyncKind::Incremental
        ]
    );
    assert_eq!(chain.calls().len(), calls_before + 4);
}

#[tokio::test]
async fn derived_accounts_need_the_seeds_xpub() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let xpub = wallet
        .clone()
        .export_onchain_wallet_account_xpub(NativeSegwit, 3)
        .await
        .unwrap();
    assert!(xpub.starts_with("tpub"));
    let other_xpub = wallet
        .clone()
        .export_onchain_wallet_account_xpub(NativeSegwit, 4)
        .await
        .unwrap();

    assert_eq!(
        wallet
            .clone()
            .add_onchain_wallet_account(NativeSegwit, 3, other_xpub)
            .await,
        Err(OnchainWalletError::AccountXpubMismatch)
    );
    for index in [0, MAX_ONCHAIN_WALLET_ACCOUNT_INDEX + 1] {
        assert_eq!(
            wallet
                .clone()
                .add_onchain_wallet_account(NativeSegwit, index, xpub.clone())
                .await,
            Err(OnchainWalletError::InvalidIndex)
        );
        assert_eq!(
            wallet
                .clone()
                .remove_onchain_wallet_account(NativeSegwit, index)
                .await,
            Err(OnchainWalletError::InvalidIndex)
        );
    }
    assert_eq!(
        wallet
            .clone()
            .remove_onchain_wallet_account(NativeSegwit, 3)
            .await,
        Err(OnchainWalletError::AccountNotRegistered)
    );
    assert_eq!(
        wallet
            .clone()
            .new_address_for_account(NativeSegwit, 3)
            .await,
        Err(OnchainWalletError::AccountNotRegistered)
    );

    wallet
        .clone()
        .add_onchain_wallet_account(NativeSegwit, 3, format!(" {xpub}\n"))
        .await
        .unwrap();
    // Adding it again is fine.
    wallet
        .clone()
        .add_onchain_wallet_account(NativeSegwit, 3, xpub.clone())
        .await
        .unwrap();
    let account = OnchainWalletAccount {
        address_type: NativeSegwit,
        account_index: 3,
    };
    assert_eq!(
        wallet.clone().list_onchain_wallet_accounts().await.unwrap(),
        vec![account]
    );

    let address = wallet
        .clone()
        .new_address_for_account(NativeSegwit, 3)
        .await
        .unwrap();
    chain.receive_confirmed(&address, 7_000);
    wallet.clone().sync().await.unwrap();
    assert_eq!(
        wallet
            .clone()
            .get_balance_for_onchain_wallet_account(NativeSegwit, 3)
            .await
            .unwrap(),
        OnchainAddressTypeBalance {
            total_sats: 7_000,
            spendable_sats: 7_000
        }
    );
    assert_eq!(
        wallet.clone().list_utxos().await.unwrap()[0].account,
        account
    );
    // An account at index 1 or above is not an address type of account 0.
    assert_eq!(
        wallet.clone().list_monitored_address_types().await.unwrap(),
        vec![NativeSegwit]
    );

    wallet
        .clone()
        .remove_onchain_wallet_account(NativeSegwit, 3)
        .await
        .unwrap();
    assert_eq!(balance(&wallet).await.total_sats, 0);
    assert!(wallet
        .clone()
        .list_onchain_wallet_accounts()
        .await
        .unwrap()
        .is_empty());
    wallet.clone().stop().await.unwrap();

    // Configured at open, the account loads from the store with its balance.
    let mut config = config(NativeSegwit);
    config.onchain_wallet_accounts = vec![OnchainWalletAccountConfig {
        address_type: NativeSegwit,
        account_index: 3,
        xpub: xpub.clone(),
    }];
    let wallet = open_with(
        dir.path(),
        &chain,
        MNEMONIC,
        Network::Regtest,
        config.clone(),
    )
    .unwrap();
    assert_eq!(balance(&wallet).await.total_sats, 7_000);
    wallet.stop().await.unwrap();

    config.onchain_wallet_accounts[0].account_index = 4;
    assert_eq!(
        open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, config).err(),
        Some(OnchainWalletError::AccountXpubMismatch)
    );
}

#[tokio::test]
async fn address_lookups_refuse_hardened_indexes_and_large_batches() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let external = OnchainKeychainKind::External;
    assert_eq!(
        wallet
            .clone()
            .address_info_for_type_at_index(NativeSegwit, external, 1 << 31)
            .await,
        Err(OnchainWalletError::InvalidIndex)
    );
    assert_eq!(
        wallet
            .clone()
            .address_infos_for_type(NativeSegwit, external, 0, 10_001)
            .await,
        Err(OnchainWalletError::InvalidIndex)
    );
    assert_eq!(
        wallet
            .clone()
            .address_infos_for_type(NativeSegwit, external, u32::MAX, 2)
            .await,
        Err(OnchainWalletError::InvalidIndex)
    );
    assert_eq!(
        wallet
            .clone()
            .reveal_receive_addresses_to(NativeSegwit, 1 << 31)
            .await,
        Err(OnchainWalletError::InvalidIndex)
    );
    assert!(wallet
        .clone()
        .address_infos_for_type(NativeSegwit, external, 5, 0)
        .await
        .unwrap()
        .is_empty());
    // Looking an address up does not reveal it.
    wallet
        .clone()
        .address_infos_for_type(NativeSegwit, external, 0, 50)
        .await
        .unwrap();
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 0);
    let change = wallet
        .clone()
        .address_info_for_type_at_index(NativeSegwit, OnchainKeychainKind::Internal, 1)
        .await
        .unwrap();
    assert_eq!(
        change.address,
        "bcrt1qkwgskuzmmwwvqajnyr7yp9hgvh5y45kg984qvy"
    );
    assert_eq!(change.keychain, OnchainKeychainKind::Internal);
}

#[tokio::test]
async fn a_sync_time_is_stored_even_when_nothing_changed() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    wallet.clone().sync().await.unwrap();
    let store = wallet.store_for_test();
    let rows = store.changeset_rows(1);
    // Nothing new on the chain: no change set row, but the account stays "full scanned".
    wallet.clone().sync().await.unwrap();
    assert_eq!(store.changeset_rows(1), rows);
    drop(store);
    wallet.stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    let result = wallet.clone().sync().await.unwrap();
    assert_eq!(kinds(&result), vec![OnchainSyncKind::Incremental]);
}

#[tokio::test]
async fn a_sync_result_that_cannot_be_stored_is_kept_for_the_next_write() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    chain.receive_confirmed(&address, 4_000);

    let store = wallet.store_for_test();
    store.fail_writes(true);
    assert!(matches!(
        wallet.clone().sync().await,
        Err(OnchainWalletError::Persistence { .. })
    ));
    // Memory is ahead of the disk, and the account is not marked as scanned.
    assert_eq!(balance(&wallet).await.total_sats, 4_000);
    assert_eq!(
        wallet.clone().status().await.unwrap().latest_sync_timestamp,
        None
    );
    store.fail_writes(false);
    drop(store);

    let next = wallet.clone().sync().await.unwrap();
    assert_eq!(kinds(&next), vec![OnchainSyncKind::FullScan]);
    wallet.stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    assert_eq!(balance(&wallet).await.total_sats, 4_000);
    assert!(wallet
        .clone()
        .status()
        .await
        .unwrap()
        .latest_sync_timestamp
        .is_some());
}

#[tokio::test]
async fn a_payment_between_two_accounts_is_listed_once() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let mut config = config(NativeSegwit);
    config.address_types_to_monitor = vec![Taproot];
    let wallet = open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, config).unwrap();
    let segwit = wallet.clone().new_address().await.unwrap();
    let txid = chain.receive_confirmed(&segwit, 10_000);
    wallet.clone().sync().await.unwrap();
    let transactions = wallet.clone().list_transactions().await.unwrap();
    assert_eq!(transactions.len(), 1);
    assert_eq!(transactions[0].txid, txid.to_string());
    assert_eq!(transactions[0].amount_sats, 10_000);
    assert!(transactions[0].is_confirmed);
}

#[tokio::test]
async fn a_transaction_with_an_impossible_amount_is_refused() {
    let max = bitcoin::Amount::MAX_MONEY.to_sat();
    for outputs in [vec![max + 1], vec![max, 1], vec![u64::MAX, u64::MAX]] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = open(dir.path(), &chain);
        let address = wallet.clone().new_address().await.unwrap();
        chain.receive_outputs(&address, &outputs);
        assert!(matches!(
            wallet.clone().sync().await,
            Err(OnchainWalletError::SyncFailed { .. })
        ));
        // Nothing of it reached the wallet, which keeps working.
        assert_eq!(balance(&wallet).await.total_sats, 0);
        assert!(wallet.clone().list_transactions().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_panic_during_a_change_is_an_error_and_the_wallet_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    wallet.clone().new_address().await.unwrap();

    assert_eq!(
        wallet.clone().panic_under_lock_for_test().await,
        Err(OnchainWalletError::Internal {
            reason: "onchain wallet test task panicked: mutation blew up".into()
        })
    );
    // The wallets may be half changed, so every call is refused, without a panic.
    for result in [
        wallet.clone().balance().await.err(),
        wallet.clone().new_address().await.err(),
        wallet.clone().sync().await.err(),
        wallet.clone().list_transactions().await.err(),
        wallet
            .clone()
            .set_electrum_server(SERVER.into())
            .await
            .err(),
    ] {
        assert!(
            matches!(result, Some(OnchainWalletError::Internal { .. })),
            "{result:?}"
        );
    }
    // Stopping still works and frees the store, which has what was written before.
    wallet.stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 1);
}

// ── Review round 1 ──────────────────────────────────────────────────────

/// A new store for a seed whose old wallet (ldk-node, or a deleted store) handed out
/// addresses past the last one that was paid.
#[tokio::test]
async fn a_payment_past_the_last_revealed_address_is_found_by_the_next_sync() {
    let chain = FakeChain::new();
    let old_dir = tempfile::tempdir().unwrap();
    let old = open(old_dir.path(), &chain);
    let mut shown = Vec::new();
    for _ in 0..4 {
        shown.push(old.clone().new_address().await.unwrap());
    }
    chain.receive_confirmed(&shown[0], 1_000);
    old.stop().await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    let wallet = open(dir.path(), &chain);
    let first = wallet.clone().sync().await.unwrap();
    assert_eq!(kinds(&first), vec![OnchainSyncKind::FullScan]);
    assert_eq!(balance(&wallet).await.total_sats, 1_000);

    // Someone pays the address the old wallet showed last. The full scan stopped at
    // index 0, so only the scripts ahead of it can find this.
    chain.receive_confirmed(&shown[3], 50_000);
    let next = wallet.clone().sync().await.unwrap();
    assert_eq!(kinds(&next), vec![OnchainSyncKind::Incremental]);
    assert_eq!(balance(&wallet).await.total_sats, 51_000);
    // Finding it revealed up to it, so the address is not handed out again.
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 4);

    // The same on the change keychain.
    let change = wallet
        .clone()
        .address_info_for_type_at_index(NativeSegwit, OnchainKeychainKind::Internal, 2)
        .await
        .unwrap();
    chain.receive_confirmed(&change.address, 7_000);
    wallet.clone().sync().await.unwrap();
    assert_eq!(balance(&wallet).await.total_sats, 58_000);

    // It survives a restart.
    wallet.stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    assert_eq!(balance(&wallet).await.total_sats, 58_000);
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 5);
}

#[tokio::test]
async fn an_incremental_sync_looks_25_addresses_ahead_and_no_further() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    wallet.clone().sync().await.unwrap();
    let external = OnchainKeychainKind::External;
    let at = |index| {
        let wallet = wallet.clone();
        async move {
            wallet
                .address_info_for_type_at_index(NativeSegwit, external, index)
                .await
                .unwrap()
                .address
        }
    };
    // Nothing is revealed, so indexes 0 to 24 are watched.
    chain.receive_confirmed(&at(25).await, 9_000);
    wallet.clone().sync().await.unwrap();
    assert_eq!(balance(&wallet).await.total_sats, 0);
    chain.receive_confirmed(&at(24).await, 4_000);
    wallet.clone().sync().await.unwrap();
    assert_eq!(balance(&wallet).await.total_sats, 4_000);
    // Index 24 is revealed now, which moves the window over index 25.
    wallet.clone().sync().await.unwrap();
    assert_eq!(balance(&wallet).await.total_sats, 13_000);
}

#[tokio::test]
async fn a_derived_account_is_watched_ahead_on_both_keychains() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let xpub = wallet
        .clone()
        .export_onchain_wallet_account_xpub(Taproot, 2)
        .await
        .unwrap();
    wallet
        .clone()
        .add_onchain_wallet_account(Taproot, 2, xpub)
        .await
        .unwrap();
    wallet.clone().sync().await.unwrap();
    for keychain in [OnchainKeychainKind::External, OnchainKeychainKind::Internal] {
        let info = wallet
            .clone()
            .address_info_for_account_at_index(Taproot, 2, keychain, 19)
            .await
            .unwrap();
        chain.receive_confirmed(&info.address, 1_000);
    }
    let result = wallet.clone().sync().await.unwrap();
    assert!(result
        .synced_accounts
        .iter()
        .all(|account| account.kind == OnchainSyncKind::Incremental));
    assert_eq!(
        wallet
            .clone()
            .get_balance_for_onchain_wallet_account(Taproot, 2)
            .await
            .unwrap()
            .total_sats,
        2_000
    );
}

/// The address of account 0 of `address_type` at index 0, from a wallet of its own.
async fn first_address_of(chain: &Arc<FakeChain>, address_type: OnchainAddressType) -> String {
    let dir = tempfile::tempdir().unwrap();
    let other = open_with(
        dir.path(),
        chain,
        MNEMONIC,
        Network::Regtest,
        config(address_type),
    )
    .unwrap();
    let address = other.clone().new_address().await.unwrap();
    other.stop().await.unwrap();
    address
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sync_does_not_join_one_planned_before_an_account_was_added() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    wallet.clone().sync().await.unwrap();
    let taproot = first_address_of(&chain, Taproot).await;
    chain.receive_confirmed(&taproot, 7_000);

    let (started, release) = pause_next_call(&chain);
    let first = tokio::spawn(wallet.clone().sync());
    wait_for(started).await;
    wallet
        .clone()
        .add_address_type_to_monitor(Taproot)
        .await
        .unwrap();
    let second = tokio::spawn(wallet.clone().sync());
    tokio::time::sleep(Duration::from_millis(200)).await;
    release.send(()).unwrap();

    assert!(!first.await.unwrap().unwrap().joined);
    let second = second.await.unwrap().unwrap();
    // The first sync never asked about the new account, so the second ran on its own.
    assert!(!second.joined);
    assert_eq!(second.synced_accounts.len(), 2);
    assert_eq!(balance(&wallet).await.total_sats, 7_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sync_does_not_join_one_planned_before_an_address_was_revealed() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    wallet.clone().sync().await.unwrap();
    // Far enough that only a revealed address finds it, not the scripts watched ahead.
    wallet
        .clone()
        .reveal_receive_addresses_to(NativeSegwit, 40)
        .await
        .unwrap();
    wallet.clone().sync().await.unwrap();

    let (started, release) = pause_next_call(&chain);
    let first = tokio::spawn(wallet.clone().sync());
    wait_for(started).await;
    wallet
        .clone()
        .reveal_receive_addresses_to(NativeSegwit, 80)
        .await
        .unwrap();
    let address = wallet
        .clone()
        .address_info_for_type_at_index(NativeSegwit, OnchainKeychainKind::External, 80)
        .await
        .unwrap()
        .address;
    chain.receive_confirmed(&address, 5_000);
    let second = tokio::spawn(wallet.clone().sync());
    tokio::time::sleep(Duration::from_millis(200)).await;
    release.send(()).unwrap();

    first.await.unwrap().unwrap();
    assert!(!second.await.unwrap().unwrap().joined);
    assert_eq!(balance(&wallet).await.total_sats, 5_000);

    // A new address counts as a change too, also when its write fails.
    let (started, release) = pause_next_call(&chain);
    let first = tokio::spawn(wallet.clone().sync());
    wait_for(started).await;
    let store = wallet.store_for_test();
    store.fail_writes(true);
    wallet.clone().new_address().await.unwrap_err();
    store.fail_writes(false);
    drop(store);
    let second = tokio::spawn(wallet.clone().sync());
    tokio::time::sleep(Duration::from_millis(200)).await;
    release.send(()).unwrap();
    first.await.unwrap().unwrap();
    assert!(!second.await.unwrap().unwrap().joined);
}

/// Waits until a full scan has asked about `count` scripts.
async fn wait_for_scripts(chain: &Arc<FakeChain>, count: usize) {
    let started = std::time::Instant::now();
    while chain.scripts_asked.load(Ordering::SeqCst) < count {
        assert!(started.elapsed() < WAIT, "the scan did not start");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopping_ends_a_running_full_scan_between_two_scripts() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    // The scan would go on for 100,000 scripts per keychain, 1 ms each.
    chain.every_script_used.store(true, Ordering::SeqCst);
    let scan = tokio::spawn(wallet.clone().full_scan(None));
    wait_for_scripts(&chain, 50).await;
    wallet.clone().stop().await.unwrap();
    let result = tokio::time::timeout(WAIT, scan)
        .await
        .expect("the scan went on");
    assert_eq!(result.unwrap(), Err(OnchainWalletError::WalletStopped));
    assert!(chain.scripts_asked.load(Ordering::SeqCst) < 5_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_change_ends_a_running_full_scan_between_two_scripts() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let mut config = config(NativeSegwit);
    config.address_types_to_monitor = vec![Taproot];
    let wallet = open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, config).unwrap();
    chain.every_script_used.store(true, Ordering::SeqCst);
    let scan = tokio::spawn(wallet.clone().full_scan(None));
    wait_for_scripts(&chain, 50).await;
    wallet
        .clone()
        .set_electrum_server("tcp://other.example:50001".into())
        .await
        .unwrap();
    let result = tokio::time::timeout(WAIT, scan)
        .await
        .expect("the scan went on");
    assert_eq!(result.unwrap(), Err(OnchainWalletError::SyncSuperseded));
    // The second account was not asked about at all.
    assert_eq!(chain.calls().len(), 1);

    // The wallet syncs on the new server as if the scan never ran.
    chain.every_script_used.store(false, Ordering::SeqCst);
    let next = wallet.clone().sync().await.unwrap();
    assert_eq!(
        kinds(&next),
        vec![OnchainSyncKind::FullScan, OnchainSyncKind::FullScan]
    );
}

#[tokio::test]
async fn a_server_that_reports_a_payment_at_every_script_cannot_scan_for_ever() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    wallet.set_full_scan_script_limit_for_test(300);
    chain.every_script_used.store(true, Ordering::SeqCst);
    assert!(matches!(
        wallet.clone().sync().await,
        Err(OnchainWalletError::SyncFailed { .. })
    ));
    // The first keychain ended at the limit; the result was dropped.
    assert_eq!(chain.scripts_asked.load(Ordering::SeqCst), 600);
    assert_eq!(
        wallet.clone().status().await.unwrap().latest_sync_timestamp,
        None
    );
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 0);

    // An honest server: the same wallet scans to the end.
    chain.every_script_used.store(false, Ordering::SeqCst);
    let result = wallet.clone().sync().await.unwrap();
    assert_eq!(kinds(&result), vec![OnchainSyncKind::FullScan]);
}

#[tokio::test]
async fn a_long_honest_full_scan_below_the_limit_completes() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    wallet.set_full_scan_script_limit_for_test(300);
    // 250 used addresses, each within the stop gap of the one before.
    let infos = wallet
        .clone()
        .address_infos_for_type(NativeSegwit, OnchainKeychainKind::External, 0, 250)
        .await
        .unwrap();
    for info in &infos {
        chain.receive(&info.address, 1_000);
    }
    let result = wallet.clone().sync().await.unwrap();
    assert_eq!(kinds(&result), vec![OnchainSyncKind::FullScan]);
    assert_eq!(balance(&wallet).await.total_sats, 250_000);
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 250);
}

#[tokio::test]
async fn amounts_that_overflow_together_are_refused_and_the_wallet_keeps_working() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    let max = bitcoin::Amount::MAX_MONEY.to_sat();
    // Each amount is possible; 9,000 of them are more than 64 bits hold.
    for _ in 0..9_000 {
        chain.receive(&address, max);
    }
    assert!(matches!(
        wallet.clone().sync().await,
        Err(OnchainWalletError::SyncFailed { .. })
    ));
    assert_eq!(balance(&wallet).await.total_sats, 0);
    assert!(wallet.clone().list_utxos().await.unwrap().is_empty());
    assert!(wallet.clone().list_transactions().await.unwrap().is_empty());
    wallet.clone().new_address().await.unwrap();
    wallet.clone().stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    assert_eq!(balance(&wallet).await.total_sats, 0);
}

#[tokio::test]
async fn the_output_bound_counts_what_earlier_syncs_stored() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    let max = bitcoin::Amount::MAX_MONEY.to_sat();
    for _ in 0..600 {
        chain.receive(&address, max);
    }
    wallet.clone().sync().await.unwrap();
    assert_eq!(balance(&wallet).await.total_sats, 600 * max);
    // Sending the same transactions again adds nothing.
    wallet.clone().sync().await.unwrap();
    wallet.clone().full_scan(None).await.unwrap();

    // 600 more would pass the bound of 1,000 times all bitcoin.
    for _ in 0..600 {
        chain.receive(&address, max);
    }
    assert!(matches!(
        wallet.clone().sync().await,
        Err(OnchainWalletError::SyncFailed { .. })
    ));
    assert_eq!(balance(&wallet).await.total_sats, 600 * max);
    assert_eq!(wallet.clone().list_transactions().await.unwrap().len(), 600);
    wallet.clone().stop().await.unwrap();
    let wallet = open(dir.path(), &chain);
    assert_eq!(balance(&wallet).await.total_sats, 600 * max);
}

#[tokio::test]
async fn one_call_reveals_at_most_ten_thousand_addresses_ahead() {
    use super::super::wallet::MAX_REVEAL_AHEAD;
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let reveal = |index| {
        wallet
            .clone()
            .reveal_receive_addresses_to(NativeSegwit, index)
    };

    // Nothing is revealed yet: indexes 0 to 9,999 are 10,000 addresses.
    assert_eq!(
        reveal(MAX_REVEAL_AHEAD).await,
        Err(OnchainWalletError::RevealLimitExceeded {
            max_index: MAX_REVEAL_AHEAD - 1
        })
    );
    assert_eq!(
        reveal(100_000).await,
        Err(OnchainWalletError::RevealLimitExceeded {
            max_index: MAX_REVEAL_AHEAD - 1
        })
    );
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 0);

    // A wallet that needs more follows `max_index` in steps.
    let target = 12_345;
    let mut steps = 0;
    loop {
        match reveal(target).await {
            Ok(()) => break,
            Err(OnchainWalletError::RevealLimitExceeded { max_index }) => {
                reveal(max_index).await.unwrap();
                steps += 1;
            }
            Err(error) => panic!("{error:?}"),
        }
    }
    assert_eq!(steps, 1);
    assert_eq!(
        wallet.clone().new_address_info().await.unwrap().index,
        target + 1
    );
    // Revealing to an index already revealed is always allowed.
    reveal(5).await.unwrap();
    assert_eq!(
        wallet.clone().reveal_receive_addresses_to(Taproot, 3).await,
        Err(OnchainWalletError::AccountNotRegistered)
    );
}

#[tokio::test]
async fn a_long_history_is_listed_in_time_linear_in_its_length() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    chain.send_prevouts.store(true, Ordering::SeqCst);
    let mut config = config(NativeSegwit);
    config.address_types_to_monitor = vec![Taproot, Legacy, NestedSegwit];
    let wallet = open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, config).unwrap();
    let mut addresses = Vec::new();
    for _ in 0..20 {
        addresses.push(wallet.clone().new_address().await.unwrap());
    }
    const COUNT: usize = 2_000;
    let mut height = chain.mine();
    for i in 0..COUNT {
        let txid = chain.receive(&addresses[i % addresses.len()], 10_000);
        if i % 100 == 0 {
            height = chain.mine();
        }
        if i < COUNT - 3 {
            chain.confirm_at(txid, height);
        }
    }

    wallet.clone().sync().await.unwrap();
    let started = std::time::Instant::now();
    let total = balance(&wallet).await.total_sats;
    let balance_time = started.elapsed();
    let started = std::time::Instant::now();
    let utxos = wallet.clone().list_utxos().await.unwrap();
    let utxos_time = started.elapsed();
    let started = std::time::Instant::now();
    let transactions = wallet.clone().list_transactions().await.unwrap();
    let list_time = started.elapsed();
    let started = std::time::Instant::now();
    wallet.clone().sync().await.unwrap();
    let second_sync_time = started.elapsed();
    assert_eq!(total, COUNT as u64 * 10_000);
    assert_eq!(utxos.len(), COUNT);
    assert_eq!(transactions.len(), COUNT);
    assert_eq!(transactions.iter().filter(|tx| !tx.is_confirmed).count(), 3);
    for transaction in &transactions {
        assert_eq!(transaction.amount_sats, 10_000);
        assert_eq!(transaction.fee_sats, Some(PREVOUT_SATS - 10_000));
    }
    // Quadratic work took 30 s here in a debug build. A slow machine gets room.
    assert!(list_time < Duration::from_secs(5), "{list_time:?}");
    assert!(balance_time < Duration::from_secs(5), "{balance_time:?}");
    assert!(utxos_time < Duration::from_secs(5), "{utxos_time:?}");
    assert!(
        second_sync_time < Duration::from_secs(10),
        "{second_sync_time:?}"
    );
}

#[tokio::test]
async fn a_payment_between_two_accounts_has_the_whole_wallets_amount_and_fee() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let mut config = config(NativeSegwit);
    config.address_types_to_monitor = vec![Taproot];
    let wallet = open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, config).unwrap();
    let segwit = wallet.clone().new_address().await.unwrap();
    let taproot = wallet.clone().new_address_for_type(Taproot).await.unwrap();
    let funding = chain.receive_confirmed(&segwit, 100_000);
    // Spends the segwit output: 60,000 to taproot, 30,000 to someone else, 10,000 fee.
    let outsider = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";
    let spend = chain.spend(
        bitcoin::OutPoint::new(funding, 0),
        &[(&taproot, 60_000), (outsider, 30_000)],
    );
    chain.confirm(spend);
    wallet.clone().sync().await.unwrap();
    // The taproot account learns the spent output on the next sync at the latest.
    wallet.clone().sync().await.unwrap();

    let transactions = wallet.clone().list_transactions().await.unwrap();
    assert_eq!(transactions.len(), 2);
    let spend_entry = transactions
        .iter()
        .find(|tx| tx.txid == spend.to_string())
        .unwrap();
    assert_eq!(spend_entry.amount_sats, 60_000 - 100_000);
    assert_eq!(spend_entry.fee_sats, Some(10_000));
    assert!(spend_entry.is_confirmed);
    assert_eq!(balance(&wallet).await.total_sats, 60_000);
}

#[tokio::test]
async fn an_idle_wallet_holds_no_lock_on_its_store() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = open(dir.path(), &chain);
    let address = wallet.clone().new_address().await.unwrap();
    chain.receive_confirmed(&address, 1_000);
    wallet.clone().sync().await.unwrap();
    balance(&wallet).await;
    wallet.clone().list_transactions().await.unwrap();

    let file = dir.path().join(STORE_FILE_NAME);
    for suffix in ["-wal", "-shm", "-journal"] {
        let side_file = dir.path().join(format!("{STORE_FILE_NAME}{suffix}"));
        assert!(!side_file.exists(), "{side_file:?}");
    }
    // Another connection gets the file's exclusive lock at once, which SQLite gives only
    // when no connection holds any lock on it.
    {
        let other = rusqlite::Connection::open(&file).unwrap();
        other.busy_timeout(Duration::ZERO).unwrap();
        let mode: String = other
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
        other
            .execute_batch(
                "PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;
                 UPDATE wallet_meta SET created_at = created_at; COMMIT;",
            )
            .unwrap();
    }
    // The wallet works on after the other connection is gone.
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 1);
}

// ── Review round 2 ──────────────────────────────────────────────────────

/// The README's steps for a wallet that comes from ldk-node: reveal to the old wallet's
/// index, then sync. The old wallet was paid at an address more than a stop gap past the
/// one before.
#[tokio::test]
async fn a_full_scan_covers_every_revealed_address_before_its_stop_gap_counts() {
    let chain = FakeChain::new();
    let old_dir = tempfile::tempdir().unwrap();
    let old = open(old_dir.path(), &chain);
    let mut shown = Vec::new();
    for _ in 0..=60 {
        shown.push(old.clone().new_address().await.unwrap());
    }
    chain.receive_confirmed(&shown[0], 1_000);
    chain.receive_confirmed(&shown[50], 70_000);
    old.stop().await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    let wallet = open(dir.path(), &chain);
    wallet
        .clone()
        .reveal_receive_addresses_to(NativeSegwit, 60)
        .await
        .unwrap();
    let first = wallet.clone().sync().await.unwrap();
    assert_eq!(kinds(&first), vec![OnchainSyncKind::FullScan]);
    assert_eq!(balance(&wallet).await.total_sats, 71_000);
    assert_eq!(wallet.clone().new_address_info().await.unwrap().index, 61);

    // The same for a full scan asked for by name, with a small stop gap.
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(dir.path(), &chain);
    wallet
        .clone()
        .reveal_receive_addresses_to(NativeSegwit, 60)
        .await
        .unwrap();
    wallet.clone().full_scan(Some(1)).await.unwrap();
    assert_eq!(balance(&wallet).await.total_sats, 71_000);

    // The script limit of a scan counts from the last revealed address on.
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(dir.path(), &chain);
    wallet.set_full_scan_script_limit_for_test(25);
    wallet
        .clone()
        .reveal_receive_addresses_to(NativeSegwit, 60)
        .await
        .unwrap();
    wallet.clone().sync().await.unwrap();
    assert_eq!(balance(&wallet).await.total_sats, 71_000);

    // Without the reveal the scan stops 20 unused addresses after index 0, as it should.
    let dir = tempfile::tempdir().unwrap();
    let wallet = open(dir.path(), &chain);
    wallet.clone().sync().await.unwrap();
    assert_eq!(balance(&wallet).await.total_sats, 1_000);
}

/// One account spends to another, and only the receiving account has synced since.
#[tokio::test]
async fn a_spend_between_accounts_is_no_receive_while_the_spender_is_behind() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let mut config = config(NativeSegwit);
    config.address_types_to_monitor = vec![Legacy];
    let wallet = open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, config).unwrap();
    let segwit = wallet.clone().new_address().await.unwrap();
    let legacy = wallet.clone().new_address_for_type(Legacy).await.unwrap();
    let funding = chain.receive_confirmed(&segwit, 100_000);
    wallet.clone().sync().await.unwrap();

    let outsider = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";
    let spend = chain.spend(
        bitcoin::OutPoint::new(funding, 0),
        &[(&legacy, 60_000), (outsider, 30_000)],
    );
    chain.confirm(spend);
    // Legacy syncs first and learns the spend; the segwit account's request fails.
    *chain.failures.lock().unwrap() = vec![None, Some(OnchainWalletError::Timeout)];
    assert_eq!(
        wallet.clone().sync().await,
        Err(OnchainWalletError::Timeout)
    );

    let transactions = wallet.clone().list_transactions().await.unwrap();
    let entry = transactions
        .iter()
        .find(|tx| tx.txid == spend.to_string())
        .unwrap();
    // The segwit account does not list the spend yet, but it knows the output it spends.
    assert_eq!(entry.amount_sats, 60_000 - 100_000);
    assert_eq!(entry.fee_sats, Some(10_000));

    wallet.clone().sync().await.unwrap();
    let transactions = wallet.clone().list_transactions().await.unwrap();
    let entry = transactions
        .iter()
        .find(|tx| tx.txid == spend.to_string())
        .unwrap();
    assert_eq!((entry.amount_sats, entry.fee_sats), (-40_000, Some(10_000)));
}

#[tokio::test]
async fn the_output_bound_holds_across_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let max = bitcoin::Amount::MAX_MONEY.to_sat();
    let segwit = first_address_of(&chain, NativeSegwit).await;
    let taproot = first_address_of(&chain, Taproot).await;
    for _ in 0..600 {
        chain.receive(&segwit, max);
        chain.receive(&taproot, max);
    }
    let both = || {
        let mut config = config(NativeSegwit);
        config.address_types_to_monitor = vec![Taproot];
        config
    };

    // Each account is under the bound of 1,000 times all bitcoin, the two together are
    // not. NativeSegwit syncs first and is applied; Taproot is refused.
    let wallet = open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, both()).unwrap();
    assert!(matches!(
        wallet.clone().sync().await,
        Err(OnchainWalletError::SyncFailed { .. })
    ));
    assert_eq!(balance(&wallet).await.total_sats, 600 * max);
    assert_eq!(
        wallet
            .clone()
            .get_balance_for_address_type(Taproot)
            .await
            .unwrap()
            .total_sats,
        0
    );
    wallet.stop().await.unwrap();

    // A store where each account was filled while the other was not loaded.
    let dir = tempfile::tempdir().unwrap();
    for address_type in [NativeSegwit, Taproot] {
        let wallet = open_with(
            dir.path(),
            &chain,
            MNEMONIC,
            Network::Regtest,
            config(address_type),
        )
        .unwrap();
        wallet.clone().sync().await.unwrap();
        assert_eq!(balance(&wallet).await.total_sats, 600 * max);
        wallet.stop().await.unwrap();
    }
    // Opening both at once is refused, with the error whose answer is to delete the store.
    assert!(matches!(
        open_with(dir.path(), &chain, MNEMONIC, Network::Regtest, both()).err(),
        Some(OnchainWalletError::StoreCorrupt { .. })
    ));
    // So is adding the second to an open wallet, which keeps working without it.
    let wallet = open(dir.path(), &chain);
    for result in [
        wallet.clone().add_address_type_to_monitor(Taproot).await,
        wallet.clone().set_primary_address_type(Taproot).await,
    ] {
        assert!(
            matches!(result, Err(OnchainWalletError::StoreCorrupt { .. })),
            "{result:?}"
        );
    }
    assert_eq!(
        wallet.clone().list_monitored_address_types().await.unwrap(),
        vec![NativeSegwit]
    );
    assert_eq!(balance(&wallet).await.total_sats, 600 * max);
    wallet.clone().sync().await.unwrap();
}
