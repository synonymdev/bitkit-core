//! Broadcasts of an account the app took away: the address type was taken off the
//! monitored ones, the account was removed, or the wallet was opened without it. The
//! account stays loaded and hidden while a stored broadcast needs it, so the broadcast is
//! settled, sent again and bumped like any other, and the app sees none of its coins.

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
async fn an_accepted_send_of_a_hidden_account_is_settled_by_the_server() {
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
async fn an_accepted_send_of_a_hidden_account_that_the_server_loses_is_dropped() {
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

        // The account is shown again as it is: the coin is free, with no sync.
        assert_eq!(balance(&wallet).await.spendable_sats, OWN);
        case.load(&wallet).await;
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
async fn an_unknown_send_of_a_hidden_account_that_never_arrived_frees_its_address() {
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
        // Its coin is not offered while the account is hidden, so a new payment cannot
        // share one. The error names the entry, and what the app can do with it works.
        assert_eq!(
            pay_the_same_address(&wallet).await,
            Err(OnchainWalletError::DroppedBroadcastPaysAddress {
                txid: sent.to_string()
            })
        );

        // Sent again.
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
async fn a_dropped_send_of_a_hidden_account_can_be_dismissed() {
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
        // Nothing is left to settle: the account is unloaded, and stays so when the
        // wallet is opened again without it.
        assert_eq!(wallet.loaded_accounts_for_test(), 2);
        wallet.clone().sync().await.unwrap();
        assert_eq!(wallet.loaded_accounts_for_test(), 1);
        let (_copy, twin) = open_copy_of(dir.path(), &chain);
        assert_eq!(twin.loaded_accounts_for_test(), 1);
        twin.clone().stop().await.unwrap();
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
async fn an_unknown_send_of_a_hidden_account_that_arrived_is_accepted() {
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
async fn a_rejected_send_leaves_nothing_for_a_hidden_account() {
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
async fn a_server_that_cannot_say_leaves_the_send_of_a_hidden_account_as_it_is() {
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

/// Native segwit as the primary type with 100,000 sats, taproot monitored with 80,000.
async fn two_types(dir: &Path, chain: &Arc<FakeChain>) -> Arc<OnchainWallet> {
    let wallet = open_with(dir, chain, MNEMONIC, Network::Regtest, config(NativeSegwit)).unwrap();
    wallet
        .clone()
        .add_address_type_to_monitor(Taproot)
        .await
        .unwrap();
    fund_type(&wallet, chain, NativeSegwit, OWN).await;
    fund_type(&wallet, chain, Taproot, OTHER).await;
    wallet.clone().sync().await.unwrap();
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);
    wallet
}

async fn taproot_coins(wallet: &Arc<OnchainWallet>) -> Vec<OnchainOutPoint> {
    spendable(wallet)
        .await
        .iter()
        .filter(|coin| coin.account.address_type == Taproot)
        .map(outpoint)
        .collect()
}

async fn remove_taproot(wallet: &Arc<OnchainWallet>) {
    wallet
        .clone()
        .remove_address_type_from_monitor(Taproot)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_live_send_of_a_removed_type_that_conflicts_with_a_dropped_one_stays_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = two_types(dir.path(), &chain).await;
    let taproot = taproot_coins(&wallet).await;
    let both: Vec<OnchainOutPoint> = spendable(&wallet).await.iter().map(outpoint).collect();
    assert_eq!((taproot.len(), both.len()), (1, 2));

    // The first spends both coins and never arrives.
    chain.plan_broadcasts(&[FakeBroadcast::Lose]);
    let lost = txid(
        &wallet
            .clone()
            .send_all_to_address(recipient(), rate(1), Some(both))
            .await
            .unwrap(),
    );
    wallet.clone().sync().await.unwrap();
    spaced_sync(&wallet).await;
    assert_eq!(state_of(&pending(&wallet).await, lost), Some(Dropped));

    // The second pays the same address from the taproot coin alone, and the server
    // takes it. The native segwit account knows it only as a conflict of the first.
    chain.plan_broadcasts(&[FakeBroadcast::Accept]);
    let live = accepted(
        &at_the_rate_named(rate(1), |rate| {
            wallet
                .clone()
                .send_all_to_address(recipient(), rate, Some(taproot.clone()))
        })
        .await
        .unwrap(),
    );
    wallet.clone().sync().await.unwrap();
    assert_eq!(state_of(&pending(&wallet).await, live), Some(Accepted));

    remove_taproot(&wallet).await;
    assert_eq!(balance(&wallet).await.total_sats, OWN);
    wallet.clone().sync().await.unwrap();
    spaced_sync(&wallet).await;
    assert!(chain.has_tx(live));
    assert_eq!(state_of(&pending(&wallet).await, live), Some(Accepted));
    assert_eq!(balance(&wallet).await.total_sats, OWN);

    chain.confirm(live);
    spaced_sync(&wallet).await;
    spaced_sync(&wallet).await;
    assert_eq!(state_of(&pending(&wallet).await, live), None);
    assert_eq!(
        wallet
            .clone()
            .dismiss_dropped_broadcast(live.to_string())
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    pay_the_same_address(&wallet).await.unwrap();
}

#[tokio::test]
async fn a_replaced_send_of_a_removed_type_goes_when_its_bump_is_six_deep() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = two_types(dir.path(), &chain).await;
    let taproot = taproot_coins(&wallet).await;
    wallet
        .clone()
        .set_primary_address_type(Taproot)
        .await
        .unwrap();
    chain.plan_broadcasts(&[FakeBroadcast::Accept, FakeBroadcast::Accept]);
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 20_000, rate(1), Some(taproot))
            .await
            .unwrap(),
    );
    let bump = accepted(
        &wallet
            .clone()
            .bump_fee_by_rbf(original.to_string(), rate(5))
            .await
            .unwrap(),
    );
    wallet.clone().sync().await.unwrap();
    wallet
        .clone()
        .set_primary_address_type(NativeSegwit)
        .await
        .unwrap();
    remove_taproot(&wallet).await;
    assert_eq!(balance(&wallet).await.total_sats, OWN);

    chain.confirm(bump);
    spaced_sync(&wallet).await;
    for _ in 0..6 {
        chain.mine();
    }
    spaced_sync(&wallet).await;
    assert_eq!(all_rows(&wallet), "");
    assert_eq!(
        wallet
            .clone()
            .rebroadcast_transaction(original.to_string())
            .await,
        Err(OnchainWalletError::TransactionNotFound)
    );
    pay_the_same_address(&wallet).await.unwrap();
    give_back(&wallet).await;
    // Nothing needs the account now: it is unloaded, and comes back as it was stored.
    assert_eq!(wallet.loaded_accounts_for_test(), 1);
    wallet
        .clone()
        .add_address_type_to_monitor(Taproot)
        .await
        .unwrap();
    wallet.clone().sync().await.unwrap();
    assert_eq!(pending(&wallet).await, vec![]);
}

/// Every stored row, tracked or not.
fn all_rows(wallet: &OnchainWallet) -> String {
    wallet.store_for_test().query_for_test(
        "SELECT COALESCE(group_concat(state || ':' || kind, ','), '')
         FROM (SELECT * FROM broadcasts ORDER BY rowid)",
    )
}

/// A payment from the taproot coin whose fee bump eats the change, which was paid to
/// the primary type: the bump pays nothing to an account the app sees.
async fn bumped_without_change(
    wallet: &Arc<OnchainWallet>,
    chain: &Arc<FakeChain>,
    bump_rate: u64,
) -> Option<(Txid, Txid)> {
    let taproot = taproot_coins(wallet).await;
    chain.plan_broadcasts(&[FakeBroadcast::Accept, FakeBroadcast::Accept]);
    let original = accepted(
        &wallet
            .clone()
            .send_to_address(recipient(), 78_850, rate(1), Some(taproot))
            .await
            .unwrap(),
    );
    let bumped = wallet
        .clone()
        .bump_fee_by_rbf(original.to_string(), rate(bump_rate))
        .await
        .ok()?;
    let bump = accepted(&bumped);
    let tx = chain.last_broadcast();
    wallet.clone().sync().await.unwrap();
    (tx.output.len() == 1 && tx.input.len() == 1).then_some((original, bump))
}

#[tokio::test]
async fn a_fee_bump_without_change_of_a_removed_type_stays_accepted() {
    let mut made = 0;
    for bump_rate in [6u64, 7, 8, 9, 10] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = two_types(dir.path(), &chain).await;
        let Some((_, bump)) = bumped_without_change(&wallet, &chain, bump_rate).await else {
            continue;
        };
        made += 1;
        assert_eq!(state_of(&pending(&wallet).await, bump), Some(Accepted));
        remove_taproot(&wallet).await;
        wallet.clone().sync().await.unwrap();
        spaced_sync(&wallet).await;
        assert!(chain.has_tx(bump));
        assert_eq!(state_of(&pending(&wallet).await, bump), Some(Accepted));
        assert_eq!(balance(&wallet).await.total_sats, OWN);

        chain.confirm(bump);
        for _ in 0..7 {
            chain.mine();
            spaced_sync(&wallet).await;
        }
        assert_eq!(all_rows(&wallet), "");
        assert_eq!(pending(&wallet).await, vec![]);
        assert_eq!(
            wallet
                .clone()
                .dismiss_dropped_broadcast(bump.to_string())
                .await,
            Err(OnchainWalletError::TransactionNotFound)
        );
        wallet
            .clone()
            .add_address_type_to_monitor(Taproot)
            .await
            .unwrap();
        wallet.clone().sync().await.unwrap();
        assert_eq!(pending(&wallet).await, vec![]);
        assert_eq!(balance(&wallet).await.total_sats, OWN);
    }
    assert!(made > 0, "no rate made a bump without change");
}

#[tokio::test]
async fn a_fee_bump_without_change_stays_accepted_when_opened_without_its_type() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = two_types(dir.path(), &chain).await;
    let (original, bump) = bumped_without_change(&wallet, &chain, 8)
        .await
        .expect("a bump without change");
    wallet.clone().stop().await.unwrap();
    drop(wallet);
    let wallet = open_with(
        dir.path(),
        &chain,
        MNEMONIC,
        Network::Regtest,
        config(NativeSegwit),
    )
    .unwrap();
    wallet.set_eviction_grace_for_test(0);
    wallet.set_misses_before_drop_for_test(2);

    // Before a sync and after one: the bump is accepted, and neither version is listed,
    // since neither pays or spends from an account the app sees.
    for synced in [false, true] {
        if synced {
            wallet.clone().sync().await.unwrap();
            spaced_sync(&wallet).await;
        }
        assert_eq!(state_of(&pending(&wallet).await, bump), Some(Accepted));
        assert_eq!(state_of(&pending(&wallet).await, original), None);
        let txs = listed(&wallet).await;
        assert!(!txs.contains(&original.to_string()) && !txs.contains(&bump.to_string()));
        assert_eq!(balance(&wallet).await.total_sats, OWN);
    }
}

#[tokio::test]
async fn a_dropped_send_of_a_removed_type_with_change_to_the_primary_is_sent_again() {
    for arrived in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = two_types(dir.path(), &chain).await;
        let taproot = taproot_coins(&wallet).await;
        chain.plan_broadcasts(&[if arrived {
            FakeBroadcast::Accept
        } else {
            FakeBroadcast::Lose
        }]);
        let sent = txid(
            &wallet
                .clone()
                .send_to_address(recipient(), 20_000, rate(1), Some(taproot))
                .await
                .unwrap(),
        );
        let tx = chain.last_broadcast();
        assert_eq!(tx.output.len(), 2);
        wallet.clone().sync().await.unwrap();
        remove_taproot(&wallet).await;
        wallet.clone().sync().await.unwrap();

        chain.drop_tx(sent);
        wallet.clone().sync().await.unwrap();
        spaced_sync(&wallet).await;
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Dropped));
        assert_eq!(balance(&wallet).await.total_sats, OWN);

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
        wallet.clone().sync().await.unwrap();
        assert_eq!(state_of(&pending(&wallet).await, sent), Some(Accepted));
        // The change is the primary type's.
        assert!(balance(&wallet).await.total_sats > OWN);
        // And its fee can be bumped, with the hidden account's coin.
        chain.plan_broadcasts(&[FakeBroadcast::Accept]);
        accepted(
            &wallet
                .clone()
                .bump_fee_by_rbf(sent.to_string(), rate(5))
                .await
                .unwrap(),
        );
    }
}

#[tokio::test]
async fn the_app_sees_nothing_of_a_hidden_account() {
    for case in CASES {
        let dir = tempfile::tempdir().unwrap();
        let chain = FakeChain::new();
        let wallet = case.funded(dir.path(), &chain).await;
        let sent = accepted(&case.send(&wallet, &chain, FakeBroadcast::Accept).await);
        // The account has a coin beside the transaction.
        let address = wallet
            .clone()
            .new_address_for_account(Taproot, case.index())
            .await
            .unwrap();
        chain.receive_confirmed(&address, 30_000);
        wallet.clone().sync().await.unwrap();
        let wallet = case.unload(wallet, dir.path(), &chain).await;
        assert_eq!(wallet.loaded_accounts_for_test(), 2);

        let hidden = OnchainWalletAccount {
            address_type: Taproot,
            account_index: case.index(),
        };
        let synced = wallet.clone().sync().await.unwrap();
        assert!(synced
            .synced_accounts
            .iter()
            .all(|one| one.account != hidden));
        assert_eq!(wallet.loaded_accounts_for_test(), 2);
        let balance = balance(&wallet).await;
        assert_eq!((balance.total_sats, balance.spendable_sats), (OWN, OWN));
        assert!(spendable(&wallet)
            .await
            .iter()
            .all(|coin| coin.account != hidden));
        let utxos = wallet.clone().list_utxos().await.unwrap();
        assert!(utxos.iter().all(|coin| coin.account != hidden));
        assert!(!listed(&wallet).await.contains(&sent.to_string()));
        let refused = Err(OnchainWalletError::AccountNotRegistered);
        assert_eq!(
            wallet
                .clone()
                .new_address_for_account(Taproot, case.index())
                .await,
            refused
        );
        assert_eq!(
            wallet
                .clone()
                .get_balance_for_onchain_wallet_account(Taproot, case.index())
                .await
                .map(|_| ()),
            Err(OnchainWalletError::AccountNotRegistered)
        );
        // A send of everything spends the coins the app sees.
        let all = wallet
            .clone()
            .prepare_send_all_to_address(recipient(), rate(1), None)
            .await
            .unwrap();
        assert_eq!(all.recipient_amount_sats() + all.mining_fee_sats(), OWN);
        all.cancel().await.unwrap();

        // In a block six deep nothing needs the account, and it is unloaded.
        chain.confirm(sent);
        for _ in 0..6 {
            chain.mine();
        }
        wallet.clone().sync().await.unwrap();
        assert_eq!(wallet.loaded_accounts_for_test(), 1);
    }
}

/// A send that was prepared from coins of a type and broadcast after the type was taken
/// off: the account is kept for it, so the server's answer is found like any other.
#[tokio::test]
async fn a_send_prepared_before_its_type_was_removed_is_settled_by_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let chain = FakeChain::new();
    let wallet = two_types(dir.path(), &chain).await;
    let prepared = wallet
        .clone()
        .prepare_send_all_to_address(recipient(), rate(2), Some(taproot_coins(&wallet).await))
        .await
        .unwrap();
    remove_taproot(&wallet).await;
    wallet.clone().sync().await.unwrap();
    assert_eq!(wallet.loaded_accounts_for_test(), 2);
    let sent = accepted(&prepared.broadcast().await.unwrap());
    for _ in 0..3 {
        spaced_sync(&wallet).await;
        assert_eq!(
            state_of(&pending(&wallet).await, sent),
            Some(OnchainBroadcastState::Accepted)
        );
    }
    assert_eq!(balance(&wallet).await.total_sats, OWN);
    chain.confirm(sent);
    wallet.clone().sync().await.unwrap();
    assert_eq!(state_of(&pending(&wallet).await, sent), None);
}
