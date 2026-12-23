//! Kotlin and Swift poll an exported future on a thread of their own, with no Tokio runtime
//! entered. These tests poll every kind of exported call that way.

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use super::super::errors::OnchainWalletError;
use super::super::types::*;
use super::super::wallet::{onchain_wallet_delete_store, OnchainWallet};
use crate::onchain::Network as CoreNetwork;

struct Unpark(std::thread::Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Polls `future` to its end on this thread, with nothing but a waker.
fn poll_without_a_runtime<F: Future>(future: F) -> F::Output {
    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "the test must not run inside a Tokio runtime"
    );
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::park(),
        }
    }
}

#[test]
fn deleting_a_store_needs_no_tokio_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap().to_string();
    assert_eq!(
        poll_without_a_runtime(onchain_wallet_delete_store(path)),
        Ok(())
    );
}

#[test]
fn the_wallets_calls_need_no_tokio_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap().to_string();
    let wallet = poll_without_a_runtime(OnchainWallet::open(
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"
            .into(),
        None,
        CoreNetwork::Regtest,
        OnchainWalletConfig {
            address_type: OnchainAddressType::NativeSegwit,
            address_types_to_monitor: Vec::new(),
            onchain_wallet_accounts: Vec::new(),
            include_untrusted_pending_in_spendable: false,
        },
        // Nothing listens on the discard port.
        "tcp://127.0.0.1:9".into(),
        path.clone(),
    ))
    .unwrap();

    // A read, a write, a sync (which waits on the sync gate and fails to connect) and a
    // server change: the kinds of work the exported calls do.
    assert_eq!(
        poll_without_a_runtime(wallet.clone().balance()),
        Ok(OnchainWalletBalance::default())
    );
    assert_eq!(
        poll_without_a_runtime(wallet.clone().new_address_info())
            .unwrap()
            .index,
        0
    );
    let sync = poll_without_a_runtime(wallet.clone().sync()).unwrap_err();
    assert!(
        matches!(
            sync,
            OnchainWalletError::Connection { .. } | OnchainWalletError::Timeout
        ),
        "{sync:?}"
    );
    let scan = poll_without_a_runtime(wallet.clone().full_scan(Some(5))).unwrap_err();
    assert!(
        matches!(
            scan,
            OnchainWalletError::Connection { .. } | OnchainWalletError::Timeout
        ),
        "{scan:?}"
    );
    poll_without_a_runtime(
        wallet
            .clone()
            .set_electrum_server("tcp://127.0.0.1:9".into()),
    )
    .unwrap();

    // A fee quote and a send (which stop at the empty wallet), a fee estimate (which
    // fails to connect) and the list of broadcasts.
    let recipient = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080".to_string();
    let rate = OnchainFeeRate { sat_per_kwu: 500 };
    assert_eq!(
        poll_without_a_runtime(wallet.clone().calculate_total_fee(
            recipient.clone(),
            10_000,
            rate,
            None
        )),
        Err(OnchainWalletError::InsufficientFunds)
    );
    assert_eq!(
        poll_without_a_runtime(wallet.clone().send_to_address(
            recipient.clone(),
            10_000,
            rate,
            None
        )),
        Err(OnchainWalletError::InsufficientFunds)
    );
    assert_eq!(
        poll_without_a_runtime(
            wallet
                .clone()
                .prepare_send_all_to_address(recipient.clone(), rate)
        )
        .err(),
        Some(OnchainWalletError::NoSpendableOutputs)
    );
    let estimate =
        poll_without_a_runtime(wallet.clone().estimate_fee_rates(vec![1, 6])).unwrap_err();
    assert!(
        matches!(
            estimate,
            OnchainWalletError::Connection { .. } | OnchainWalletError::Timeout
        ),
        "{estimate:?}"
    );
    assert_eq!(
        poll_without_a_runtime(wallet.clone().list_pending_broadcasts()),
        Ok(Vec::new())
    );
    assert_eq!(
        poll_without_a_runtime(wallet.clone().list_spendable_outputs()),
        Ok(Vec::new())
    );
    assert_eq!(
        poll_without_a_runtime(onchain_wallet_delete_store(path.clone())),
        Err(OnchainWalletError::StoreInUse)
    );
    poll_without_a_runtime(wallet.stop()).unwrap();
    assert_eq!(
        poll_without_a_runtime(onchain_wallet_delete_store(path)),
        Ok(())
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
