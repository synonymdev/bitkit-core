//! Broadcasts of an account that is not loaded any more: the address type was taken off
//! the monitored ones, the account was removed, or the wallet was opened without it. No
//! wallet knows the transaction then, and what the server says of it settles the row.

use std::path::Path;
use std::sync::Arc;

use bitcoin::{Network, Txid};

use super::super::errors::OnchainWalletError;
use super::super::types::*;
use super::super::wallet::OnchainWallet;
use super::send::*;
use super::support::*;

use OnchainAddressType::{NativeSegwit, Taproot};
use OnchainBroadcastRejection as Rejection;
use OnchainBroadcastState::{Accepted, Dropped, Unknown};

/// Which account the send is made from, and how it stops being loaded.
#[derive(Clone, Copy)]
struct Case {
    /// Account 1 of taproot, added by the app; otherwise taproot as a monitored type.
    derived: bool,
    /// The wallet is closed and opened without the account; otherwise it is removed.
    reopened: bool,
}

const CASES: [Case; 4] = [
    Case {
        derived: false,
        reopened: false,
    },
    Case {
        derived: false,
        reopened: true,
    },
    Case {
        derived: true,
        reopened: false,
    },
    Case {
        derived: true,
        reopened: true,
    },
];

const OWN: u64 = 100_000;
const OTHER: u64 = 80_000;

impl Case {
    fn index(self) -> u32 {
        u32::from(self.derived)
    }

    async fn xpub(self, wallet: &Arc<OnchainWallet>) -> String {
        wallet
            .clone()
            .export_onchain_wallet_account_xpub(Taproot, 1)
            .await
            .unwrap()
    }

    async fn load(self, wallet: &Arc<OnchainWallet>) {
        if self.derived {
            let xpub = self.xpub(wallet).await;
            wallet
                .clone()
                .add_onchain_wallet_account(Taproot, 1, xpub)
                .await
                .unwrap();
        } else {
            wallet
                .clone()
                .add_address_type_to_monitor(Taproot)
                .await
                .unwrap();
        }
    }

    /// A wallet with a native segwit coin and a coin of the other account.
    async fn funded(self, dir: &Path, chain: &Arc<FakeChain>) -> Arc<OnchainWallet> {
        let wallet =
            open_with(dir, chain, MNEMONIC, Network::Regtest, config(NativeSegwit)).unwrap();
        self.load(&wallet).await;
        fund_type(&wallet, chain, NativeSegwit, OWN).await;
        let address = wallet
            .clone()
            .new_address_for_account(Taproot, self.index())
            .await
            .unwrap();
        chain.receive_confirmed(&address, OTHER);
        wallet.clone().sync().await.unwrap();
        self.tune(&wallet);
        assert_eq!(balance(&wallet).await.spendable_sats, OWN + OTHER);
        wallet
    }

    fn tune(self, wallet: &Arc<OnchainWallet>) {
        wallet.set_eviction_grace_for_test(0);
        wallet.set_misses_before_drop_for_test(2);
    }

    /// Sends the other account's coin to someone else, with no change.
    async fn send(
        self,
        wallet: &Arc<OnchainWallet>,
        chain: &Arc<FakeChain>,
        outcome: FakeBroadcast,
    ) -> OnchainSendResult {
        let coins: Vec<OnchainOutPoint> = spendable(wallet)
            .await
            .iter()
            .filter(|coin| coin.account.address_type == Taproot)
            .map(outpoint)
            .collect();
        assert_eq!(coins.len(), 1);
        chain.plan_broadcasts(&[outcome]);
        wallet
            .clone()
            .send_all_to_address(recipient(), rate(1), Some(coins))
            .await
            .unwrap()
    }

    /// Unloads the account, and gives the wallet to go on with.
    async fn unload(
        self,
        wallet: Arc<OnchainWallet>,
        dir: &Path,
        chain: &Arc<FakeChain>,
    ) -> Arc<OnchainWallet> {
        if self.reopened {
            wallet.clone().stop().await.unwrap();
            drop(wallet);
            let wallet =
                open_with(dir, chain, MNEMONIC, Network::Regtest, config(NativeSegwit)).unwrap();
            self.tune(&wallet);
            return wallet;
        }
        if self.derived {
            wallet
                .clone()
                .remove_onchain_wallet_account(Taproot, 1)
                .await
                .unwrap();
        } else {
            wallet
                .clone()
                .remove_address_type_from_monitor(Taproot)
                .await
                .unwrap();
        }
        wallet
    }
}

fn state_of(rows: &[OnchainPendingBroadcast], txid: Txid) -> Option<OnchainBroadcastState> {
    rows.iter()
        .find(|row| row.txid == txid.to_string())
        .map(|row| row.state)
}

/// A sync a minute after the last one, as the second miss of a transaction needs.
async fn spaced_sync(wallet: &Arc<OnchainWallet>) {
    wallet.age_misses_for_test(60);
    wallet.clone().sync().await.unwrap();
}

async fn pay_the_same_address(wallet: &Arc<OnchainWallet>) -> Result<Txid, OnchainWalletError> {
    wallet
        .clone()
        .prepare_send_to_address(recipient(), 20_000, rate(1), None)
        .await
        .map(|prepared| prepared.txid().parse().unwrap())
}

async fn give_back(wallet: &Arc<OnchainWallet>) {
    assert_eq!(wallet.held_for_test().0, 0, "a prepared send is still held");
}

#[tokio::test]
async fn an_accepted_send_of_an_unloaded_account_is_settled_by_the_server() {
    for case in CASES {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = case.funded(dir.path(), &chain).await;
        let sent = accepted(&case.send(&wallet, &chain, FakeBroadcast::Accept).await);
        let wallet = case.unload(wallet, dir.path(), &chain).await;
        assert_eq!(balance(&wallet).await.spendable_sats, OWN);

        // The server lists it: accepted, as before.
        spaced_sync(&wallet).await;
        spaced_sync(&wallet).await;
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Accepted));
        assert_eq!(chain.lookups.lock().unwrap().last(), Some(&sent));

        // In a block it leaves the list, and the row goes when the block is six deep.
        chain.confirm(sent);
        spaced_sync(&wallet).await;
        assert_eq!(pending(&wallet).await, vec![]);
        assert_eq!(stored_rows(&wallet), "confirmed:send_all:1");
        assert_eq!(
            wallet
                .clone()
                .dismiss_dropped_broadcast(sent.to_string())
                .await,
            Err(OnchainWalletError::TransactionNotFound)
        );
        for _ in 0..4 {
            chain.mine();
        }
        spaced_sync(&wallet).await;
        assert_eq!(stored_rows(&wallet), "confirmed:send_all:1");
        chain.mine();
        spaced_sync(&wallet).await;
        assert_eq!(stored_rows(&wallet), "");

        // With the account back, one sync finds the coin spent.
        case.load(&wallet).await;
        wallet.clone().sync().await.unwrap();
        let balance = balance(&wallet).await;
        assert_eq!((balance.total_sats, balance.spendable_sats), (OWN, OWN));
    }
}

#[tokio::test]
async fn an_accepted_send_of_an_unloaded_account_that_the_server_loses_is_dropped() {
    for case in CASES {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = case.funded(dir.path(), &chain).await;
        let sent = accepted(&case.send(&wallet, &chain, FakeBroadcast::Accept).await);
        let tx = chain.last_broadcast();
        let wallet = case.unload(wallet, dir.path(), &chain).await;

        chain.drop_tx(sent);
        // One sync misses it, and one right after it changes nothing.
        wallet.clone().sync().await.unwrap();
        wallet.clone().sync().await.unwrap();
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Accepted));
        // The second miss, a minute later, drops it.
        spaced_sync(&wallet).await;
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Dropped));

        // The server has it again: one sync says so.
        assert!(chain.relay(&tx));
        wallet.clone().sync().await.unwrap();
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Accepted));
        chain.drop_tx(sent);
        wallet.clone().sync().await.unwrap();
        spaced_sync(&wallet).await;
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Dropped));

        // The account comes back with the transaction as it had it, and nothing is
        // taken out of it before a server is asked. The server missed it twice
        // already, so the one sync that follows is enough.
        case.load(&wallet).await;
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Unknown));
        assert_eq!(balance(&wallet).await.spendable_sats, OWN);
        wallet.clone().sync().await.unwrap();
        let balance = balance(&wallet).await;
        assert_eq!(
            (balance.total_sats, balance.spendable_sats),
            (OWN + OTHER, OWN + OTHER)
        );
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Dropped));
        // And the entry is the ordinary dropped one: it can be sent again.
        chain.plan_broadcasts(&[FakeBroadcast::Accept]);
        resent(
            &wallet
                .clone()
                .rebroadcast_transaction(sent.to_string())
                .await
                .unwrap(),
        );
        assert_eq!(self::balance(&wallet).await.spendable_sats, OWN);
    }
}

#[tokio::test]
async fn an_unknown_send_of_an_unloaded_account_that_never_arrived_frees_its_address() {
    for case in CASES {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = case.funded(dir.path(), &chain).await;
        let sent = txid(&case.send(&wallet, &chain, FakeBroadcast::Lose).await);
        let wallet = case.unload(wallet, dir.path(), &chain).await;
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Unknown));

        // Until the server said twice that it does not have it, it may be on its way.
        wallet.clone().sync().await.unwrap();
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Unknown));
        assert_eq!(
            pay_the_same_address(&wallet).await,
            Err(OnchainWalletError::UnsettledBroadcastPaysAddress {
                txid: sent.to_string()
            })
        );
        spaced_sync(&wallet).await;
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Dropped));
        // Its coins are not this wallet's now, so a new payment cannot share one. The
        // error names the entry, and what the app can do with it works.
        assert_eq!(
            pay_the_same_address(&wallet).await,
            Err(OnchainWalletError::DroppedBroadcastPaysAddress {
                txid: sent.to_string()
            })
        );

        // A fee bump needs the account's keys: not while it is unloaded.
        assert_eq!(
            wallet
                .clone()
                .bump_fee_by_rbf(sent.to_string(), rate(5))
                .await,
            Err(OnchainWalletError::TransactionNotFound)
        );
        // Sent again from the stored bytes.
        chain.plan_broadcasts(&[FakeBroadcast::Accept]);
        assert_eq!(
            resent(
                &wallet
                    .clone()
                    .rebroadcast_transaction(sent.to_string())
                    .await
                    .unwrap()
            ),
            sent
        );
        assert!(chain.has_tx(sent));
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Accepted));
        // The payment is settled: a new one to the address is a new payment.
        pay_the_same_address(&wallet).await.unwrap();
        wallet.clone().sync().await.unwrap();
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Accepted));

        case.load(&wallet).await;
        wallet.clone().sync().await.unwrap();
        let balance = balance(&wallet).await;
        assert_eq!(balance.total_sats, OWN);
    }
}

#[tokio::test]
async fn a_dropped_send_of_an_unloaded_account_can_be_dismissed() {
    for case in CASES {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = case.funded(dir.path(), &chain).await;
        let sent = txid(&case.send(&wallet, &chain, FakeBroadcast::Lose).await);
        let wallet = case.unload(wallet, dir.path(), &chain).await;
        // Not while it may be on its way.
        wallet.clone().sync().await.unwrap();
        assert!(wallet
            .clone()
            .dismiss_dropped_broadcast(sent.to_string())
            .await
            .is_err());
        spaced_sync(&wallet).await;
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Dropped));
        wallet
            .clone()
            .dismiss_dropped_broadcast(sent.to_string())
            .await
            .unwrap();
        assert_eq!(pending(&wallet).await, vec![]);
        pay_the_same_address(&wallet).await.unwrap();
        give_back(&wallet).await;

        // With the account back the coin is the wallet's after one sync.
        case.load(&wallet).await;
        wallet.clone().sync().await.unwrap();
        let balance = balance(&wallet).await;
        assert_eq!(
            (balance.total_sats, balance.spendable_sats),
            (OWN + OTHER, OWN + OTHER)
        );
        assert_eq!(pending(&wallet).await, vec![]);
    }
}

#[tokio::test]
async fn an_unknown_send_of_an_unloaded_account_that_arrived_is_accepted() {
    for case in CASES {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = case.funded(dir.path(), &chain).await;
        let sent = txid(
            &case
                .send(&wallet, &chain, FakeBroadcast::AcceptAndLoseReply)
                .await,
        );
        let wallet = case.unload(wallet, dir.path(), &chain).await;
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Unknown));
        wallet.clone().sync().await.unwrap();
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Accepted));
        pay_the_same_address(&wallet).await.unwrap();

        // Confirmed while the account is away, and the account comes back before the
        // block is deep.
        chain.confirm(sent);
        wallet.clone().sync().await.unwrap();
        assert_eq!(pending(&wallet).await, vec![]);
        case.load(&wallet).await;
        wallet.clone().sync().await.unwrap();
        let balance = balance(&wallet).await;
        assert_eq!((balance.total_sats, balance.spendable_sats), (OWN, OWN));
        assert_eq!(stored_rows(&wallet), "confirmed:send_all:1");
        for _ in 0..5 {
            chain.mine();
        }
        wallet.clone().sync().await.unwrap();
        assert_eq!(stored_rows(&wallet), "");
    }
}

#[tokio::test]
async fn a_rejected_send_leaves_nothing_for_an_unloaded_account() {
    for case in CASES {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = case.funded(dir.path(), &chain).await;
        let result = case
            .send(&wallet, &chain, FakeBroadcast::Reject(Rejection::FeeTooLow))
            .await;
        assert!(matches!(result, OnchainSendResult::Rejected { .. }));
        let wallet = case.unload(wallet, dir.path(), &chain).await;
        assert_eq!(stored_rows(&wallet), "");
        spaced_sync(&wallet).await;
        pay_the_same_address(&wallet).await.unwrap();
        give_back(&wallet).await;
        case.load(&wallet).await;
        wallet.clone().sync().await.unwrap();
        assert_eq!(balance(&wallet).await.spendable_sats, OWN + OTHER);
    }
}

#[tokio::test]
async fn a_server_that_cannot_say_leaves_the_send_of_an_unloaded_account_as_it_is() {
    let case = CASES[0];
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = case.funded(dir.path(), &chain).await;
    let sent = txid(&case.send(&wallet, &chain, FakeBroadcast::Lose).await);
    let wallet = case.unload(wallet, dir.path(), &chain).await;
    // The history of the recipient's script is too long to judge by.
    chain
        .lookup_cannot_tell
        .store(true, std::sync::atomic::Ordering::SeqCst);
    for _ in 0..3 {
        spaced_sync(&wallet).await;
    }
    assert_eq!(state_of(&pending(&wallet).await, sent), Some(Unknown));
    // Sending it again is what is left, and works.
    chain.plan_broadcasts(&[FakeBroadcast::Accept]);
    wallet
        .clone()
        .rebroadcast_transaction(sent.to_string())
        .await
        .unwrap();
    assert_eq!(state_of(&pending(&wallet).await, sent), Some(Accepted));
}
