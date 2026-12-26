//! `ActivityDB::apply_onchain_wallet_events`.

use super::{ActivityDB, OnchainActivity, PaymentType, PreActivityMetadata, TxOutput};
use crate::modules::onchain_wallet::{
    OnchainEventTransaction, OnchainFeeRate, OnchainWalletEvent, OnchainWalletEventKind,
};

const WALLET: &str = "bitkit";
const OURS: &str = "bcrt1qours";
const THEIRS: &str = "bcrt1qtheirs";

fn new_db() -> (tempfile::TempDir, ActivityDB) {
    let dir = tempfile::tempdir().unwrap();
    let db = ActivityDB::new(dir.path().join("activity.db").to_str().unwrap()).unwrap();
    (dir, db)
}

/// The details of a transaction that took `sent` from the wallet and paid it `received`.
fn details(sent: u64, received: u64, fee: Option<u64>) -> OnchainEventTransaction {
    OnchainEventTransaction {
        amount_sats: received as i64 - sent as i64,
        fee_sats: fee,
        fee_rate: fee.map(|fee| OnchainFeeRate {
            sat_per_kwu: fee * 1000 / 560,
        }),
        address: Some(if sent > received { THEIRS } else { OURS }.to_string()),
        first_seen: 1_000,
        inputs: Vec::new(),
        outputs: vec![TxOutput {
            scriptpubkey: "0014ab".to_string(),
            scriptpubkey_type: Some("p2wpkh".to_string()),
            scriptpubkey_address: Some(OURS.to_string()),
            value: received as i64,
            n: 0,
        }],
    }
}

fn event(txid: &str, kind: OnchainWalletEventKind) -> OnchainWalletEvent {
    OnchainWalletEvent {
        id: 0,
        txid: txid.to_string(),
        own: false,
        history: false,
        kind,
    }
}

fn received(txid: &str, transaction: OnchainEventTransaction) -> OnchainWalletEvent {
    event(txid, OnchainWalletEventKind::Received { transaction })
}

fn confirmed(txid: &str, transaction: OnchainEventTransaction, time: u64) -> OnchainWalletEvent {
    event(
        txid,
        OnchainWalletEventKind::Confirmed {
            transaction,
            block_hash: "00".repeat(32),
            block_height: 7,
            block_time: time,
        },
    )
}

fn replaced(txid: &str, by: &[&str]) -> OnchainWalletEvent {
    let conflicts = by.iter().map(|txid| txid.to_string()).collect();
    event(txid, OnchainWalletEventKind::Replaced { conflicts })
}

fn get(db: &ActivityDB, txid: &str) -> OnchainActivity {
    db.get_activity_by_tx_id(WALLET, txid).unwrap().unwrap()
}

/// Everything the database holds about `txids`, without the times of its own writes.
fn state(db: &ActivityDB, txids: &[&str]) -> Vec<String> {
    txids
        .iter()
        .map(
            |txid| match db.get_activity_by_tx_id(WALLET, txid).unwrap() {
                None => format!("{txid}: none"),
                Some(mut activity) => {
                    activity.created_at = None;
                    activity.updated_at = None;
                    let mut tags = db.get_tags(WALLET, &activity.id).unwrap();
                    tags.sort();
                    let details = db.get_transaction_details(WALLET, txid).unwrap();
                    format!("{activity:?} {tags:?} {details:?}")
                }
            },
        )
        .collect()
}

/// An activity as an app made it from a payment of ldk-node.
fn app_made(id: &str, txid: &str, tx_type: PaymentType, value: u64, fee: u64) -> OnchainActivity {
    OnchainActivity {
        wallet_id: WALLET.to_string(),
        id: id.to_string(),
        tx_type,
        tx_id: txid.to_string(),
        value,
        fee,
        fee_rate: 9,
        address: "bcrt1qstored".to_string(),
        confirmed: true,
        timestamp: 500,
        is_boosted: false,
        boost_tx_ids: Vec::new(),
        is_transfer: false,
        does_exist: true,
        confirm_timestamp: Some(600),
        channel_id: None,
        transfer_tx_id: None,
        contact: None,
        created_at: None,
        updated_at: None,
        seen_at: None,
    }
}

/// What ldk-node reports for a transaction, which the apps store as `value` and `fee`:
/// `amount_msat` and `fee_paid_msat` of `Wallet::update_payment_store`, in sats.
fn ldk_node(sent: u64, received: u64, fee: Option<u64>) -> (PaymentType, u64, u64) {
    let fee = fee.unwrap_or(0);
    if sent > received {
        let amount = sent.saturating_sub(fee).saturating_sub(received);
        (PaymentType::Sent, amount, fee)
    } else {
        let amount = received.saturating_sub(sent.saturating_sub(fee));
        (PaymentType::Received, amount, fee)
    }
}

#[test]
fn a_new_activity_has_the_value_and_fee_the_apps_store_today() {
    // (what, sent, received, fee, value, fee stored)
    let cases = [
        ("an incoming payment", 0, 50_000, None, 50_000, 0),
        (
            "a payment with change",
            100_000,
            59_700,
            Some(300),
            40_000,
            300,
        ),
        ("a send of everything", 100_000, 0, Some(300), 99_700, 300),
        (
            "a payment to an own address",
            100_000,
            99_700,
            Some(300),
            0,
            300,
        ),
        (
            "a CPFP child to ourselves",
            50_000,
            48_000,
            Some(2_000),
            0,
            2_000,
        ),
        (
            "a payment whose fee is unknown",
            100_000,
            59_700,
            None,
            40_300,
            0,
        ),
    ];
    for (n, (what, sent, received, fee, value, fee_stored)) in cases.into_iter().enumerate() {
        let (_dir, mut db) = new_db();
        let txid = format!("tx{n}");
        let created = db
            .apply_onchain_wallet_events(WALLET, &[received_event(&txid, sent, received, fee)])
            .unwrap();
        assert_eq!(created, [txid.as_str()], "{what}");
        let activity = get(&db, &txid);
        assert_eq!(
            (activity.value, activity.fee),
            (value, fee_stored),
            "{what}"
        );
        let (tx_type, ldk_value, ldk_fee) = ldk_node(sent, received, fee);
        assert_eq!(
            (activity.tx_type, activity.value, activity.fee),
            (tx_type.clone(), ldk_value, ldk_fee),
            "{what}"
        );
        assert_eq!(activity.id, txid);
        assert!(!activity.confirmed && activity.does_exist);
        assert_eq!(activity.timestamp, 1_000);

        // An activity the app made from ldk-node's numbers keeps them.
        let (_dir, mut db) = new_db();
        db.insert_onchain_activity(&app_made("app-id", &txid, tx_type, ldk_value, ldk_fee))
            .unwrap();
        let mut event = confirmed(&txid, details(sent, received, fee), 600);
        event.history = true;
        assert!(db
            .apply_onchain_wallet_events(WALLET, &[event])
            .unwrap()
            .is_empty());
        let activity = get(&db, &txid);
        assert_eq!(
            (activity.id.as_str(), activity.value, activity.fee),
            ("app-id", ldk_value, ldk_fee),
            "{what}"
        );
    }
}

fn received_event(txid: &str, sent: u64, paid: u64, fee: Option<u64>) -> OnchainWalletEvent {
    received(txid, details(sent, paid, fee))
}

#[test]
fn a_fee_learned_later_lowers_only_the_value_stored_without_it() {
    let (_dir, mut db) = new_db();
    db.apply_onchain_wallet_events(WALLET, &[received_event("a", 100_000, 59_700, None)])
        .unwrap();
    assert_eq!((get(&db, "a").value, get(&db, "a").fee), (40_300, 0));
    let with_fee = confirmed("a", details(100_000, 59_700, Some(300)), 2_000);
    db.apply_onchain_wallet_events(WALLET, std::slice::from_ref(&with_fee))
        .unwrap();
    assert_eq!((get(&db, "a").value, get(&db, "a").fee), (40_000, 300));
    // The older event again does not bring the fee back into the value.
    db.apply_onchain_wallet_events(
        WALLET,
        &[received_event("a", 100_000, 59_700, None), with_fee],
    )
    .unwrap();
    assert_eq!((get(&db, "a").value, get(&db, "a").fee), (40_000, 300));

    // A larger value the app stored stays: with a fee, and on a transfer without one.
    let mut larger = app_made("b-id", "b", PaymentType::Sent, 40_300, 250);
    db.insert_onchain_activity(&larger).unwrap();
    larger = app_made("c-id", "c", PaymentType::Sent, 40_300, 0);
    larger.is_transfer = true;
    db.insert_onchain_activity(&larger).unwrap();
    for txid in ["b", "c"] {
        db.apply_onchain_wallet_events(
            WALLET,
            &[confirmed(txid, details(100_000, 59_700, Some(300)), 600)],
        )
        .unwrap();
        assert_eq!(get(&db, txid).value, 40_300, "{txid}");
    }
    assert_eq!(get(&db, "b").fee, 300);

    // An event that does not know the fee leaves the value and fee an app stored.
    db.insert_onchain_activity(&app_made("d-id", "d", PaymentType::Sent, 40_000, 300))
        .unwrap();
    db.apply_onchain_wallet_events(
        WALLET,
        &[confirmed("d", details(100_000, 59_700, None), 600)],
    )
    .unwrap();
    assert_eq!((get(&db, "d").value, get(&db, "d").fee), (40_000, 300));
}

#[test]
fn an_activity_the_app_made_keeps_what_the_app_stored() {
    let (_dir, mut db) = new_db();
    let mut stored = app_made("payment-7", "a", PaymentType::Sent, 90_000, 300);
    stored.contact = Some("pubky-of-a-friend".to_string());
    stored.is_boosted = true;
    stored.boost_tx_ids = vec!["older".to_string()];
    stored.seen_at = Some(700);
    db.insert_onchain_activity(&stored).unwrap();
    db.add_tags(WALLET, "payment-7", &["rent".to_string()])
        .unwrap();
    db.mark_activity_as_seen(WALLET, "payment-7", 700).unwrap();

    let mut history = confirmed("a", details(100_000, 59_700, Some(300)), 650);
    history.history = true;
    let created = db.apply_onchain_wallet_events(WALLET, &[history]).unwrap();
    assert!(created.is_empty());
    let after = get(&db, "a");
    assert_eq!(after.id, "payment-7");
    assert_eq!(after.contact.as_deref(), Some("pubky-of-a-friend"));
    assert_eq!(db.get_tags(WALLET, "payment-7").unwrap(), ["rent"]);
    assert_eq!(after.value, 90_000);
    assert_eq!(after.fee_rate, 9);
    assert_eq!(after.address, "bcrt1qstored");
    assert_eq!(after.seen_at, Some(700));
    assert!(after.is_boosted);
    assert_eq!(after.boost_tx_ids, ["older"]);
    assert_eq!(after.timestamp, 500);
    assert!(after.confirmed);
    assert_eq!(after.confirm_timestamp, Some(650));
    assert!(db.get_activity_by_id(WALLET, "a").unwrap().is_none());
    assert!(db.get_transaction_details(WALLET, "a").unwrap().is_some());
}

#[test]
fn the_activities_of_a_channel_open_and_close_keep_their_transfer_details() {
    let (_dir, mut db) = new_db();
    // The open: the app stores what went to the channel. The wallet sees what left it.
    let mut open = app_made("open-id", "open", PaymentType::Sent, 80_000, 400);
    open.is_transfer = true;
    open.channel_id = Some("channel-1".to_string());
    open.transfer_tx_id = Some("open".to_string());
    open.address = "bcrt1qfunding".to_string();
    db.insert_onchain_activity(&open).unwrap();
    // The close: the app stores the channel's balance and no address of the wallet.
    let mut close = app_made("close-id", "close", PaymentType::Received, 79_000, 0);
    close.is_transfer = true;
    close.channel_id = Some("channel-1".to_string());
    close.transfer_tx_id = Some("open".to_string());
    close.address = "bcrt1qclose".to_string();
    db.insert_onchain_activity(&close).unwrap();
    let before = state(&db, &["open", "close"]);

    let mut events = vec![
        confirmed("open", details(100_000, 19_600, Some(400)), 600),
        confirmed("close", details(0, 78_500, None), 600),
    ];
    events.iter_mut().for_each(|event| event.history = true);
    assert!(db
        .apply_onchain_wallet_events(WALLET, &events)
        .unwrap()
        .is_empty());

    for (txid, id, value) in [("open", "open-id", 80_000), ("close", "close-id", 79_000)] {
        let after = get(&db, txid);
        assert_eq!(after.id, id);
        assert!(after.is_transfer);
        assert_eq!(after.channel_id.as_deref(), Some("channel-1"));
        assert_eq!(after.transfer_tx_id.as_deref(), Some("open"));
        assert_eq!(after.value, value);
    }
    assert_eq!(get(&db, "open").address, "bcrt1qfunding");
    assert_eq!(get(&db, "close").address, "bcrt1qclose");
    // Nothing but the stored transaction details changed.
    let strip = |lines: Vec<String>| -> Vec<String> {
        lines
            .into_iter()
            .map(|line| {
                line.split(" Some(TransactionDetails")
                    .next()
                    .unwrap()
                    .to_string()
            })
            .map(|line| line.trim_end_matches(" None").to_string())
            .collect()
    };
    assert_eq!(strip(state(&db, &["open", "close"])), strip(before));
}

/// A payment that is received, confirmed, reorged, confirmed again, a second one that is
/// replaced by a third, and a fourth that is evicted.
fn a_history() -> Vec<OnchainWalletEvent> {
    vec![
        received_event("a", 0, 50_000, None),
        received_event("b", 100_000, 59_700, Some(300)),
        confirmed("a", details(0, 50_000, None), 2_000),
        event("a", OnchainWalletEventKind::Reorged),
        received_event("c", 100_000, 59_000, Some(1_000)),
        replaced("b", &["c"]),
        confirmed("a", details(0, 50_000, None), 2_100),
        received_event("d", 0, 7_000, None),
        event("d", OnchainWalletEventKind::Evicted),
        confirmed("c", details(100_000, 59_000, Some(1_000)), 2_200),
    ]
}

const HISTORY_TXIDS: [&str; 4] = ["a", "b", "c", "d"];

#[test]
fn events_change_the_activities_as_the_wallets_list_changed() {
    let (_dir, mut db) = new_db();
    let created = db
        .apply_onchain_wallet_events(WALLET, &a_history())
        .unwrap();
    assert_eq!(created, ["a", "b", "c", "d"]);

    let a = get(&db, "a");
    assert_eq!(a.tx_type, PaymentType::Received);
    assert!(a.confirmed && a.does_exist);
    assert_eq!(a.confirm_timestamp, Some(2_100));
    assert_eq!(a.address, OURS);

    let b = get(&db, "b");
    assert!(!b.does_exist && !b.is_boosted && !b.confirmed);
    let c = get(&db, "c");
    assert!(c.does_exist && c.is_boosted && c.confirmed);
    assert_eq!(c.boost_tx_ids, ["b"]);
    assert_eq!((c.value, c.fee, c.fee_rate), (40_000, 1_000, 7));
    assert_eq!(c.address, THEIRS);

    let d = get(&db, "d");
    assert!(!d.does_exist && !d.confirmed);

    // The parts on their own.
    let (_dir, mut db) = new_db();
    db.apply_onchain_wallet_events(WALLET, &a_history()[..3])
        .unwrap();
    assert!(get(&db, "a").confirmed);
    assert_eq!(get(&db, "a").timestamp, 1_000);
    db.apply_onchain_wallet_events(WALLET, &a_history()[3..4])
        .unwrap();
    let a = get(&db, "a");
    assert!(!a.confirmed && a.does_exist);
    assert_eq!(a.confirm_timestamp, None);
}

#[test]
fn every_event_applied_twice_changes_nothing_more() {
    let (_dir, mut once) = new_db();
    once.apply_onchain_wallet_events(WALLET, &a_history())
        .unwrap();
    let expected = state(&once, &HISTORY_TXIDS);

    // Each event twice in a row.
    let (_dir, mut twice) = new_db();
    for event in a_history() {
        let first = twice
            .apply_onchain_wallet_events(WALLET, std::slice::from_ref(&event))
            .unwrap();
        let after_first = state(&twice, &HISTORY_TXIDS);
        let second = twice
            .apply_onchain_wallet_events(WALLET, std::slice::from_ref(&event))
            .unwrap();
        assert!(second.is_empty(), "{event:?} created {second:?} again");
        assert!(first.len() <= 1);
        assert_eq!(state(&twice, &HISTORY_TXIDS), after_first, "{event:?}");
    }
    assert_eq!(state(&twice, &HISTORY_TXIDS), expected);
}

#[test]
fn events_read_again_after_a_crash_end_in_the_same_activities() {
    let (_dir, mut once) = new_db();
    once.apply_onchain_wallet_events(WALLET, &a_history())
        .unwrap();
    let expected = state(&once, &HISTORY_TXIDS);

    // The app applied the first `applied` events, stopped before it acknowledged any, and
    // reads all of them again: older events arrive after newer ones were applied.
    let history = a_history();
    for applied in 1..=history.len() {
        let (_dir, mut db) = new_db();
        db.apply_onchain_wallet_events(WALLET, &history[..applied])
            .unwrap();
        let created = db.apply_onchain_wallet_events(WALLET, &history).unwrap();
        assert_eq!(state(&db, &HISTORY_TXIDS), expected, "after {applied}");
        // Only what the first call did not create is new.
        let known: Vec<&str> = history[..applied]
            .iter()
            .map(|event| event.txid.as_str())
            .collect();
        assert!(created.iter().all(|txid| !known.contains(&txid.as_str())));
    }
}

#[test]
fn an_activity_with_the_txid_of_another_transaction_as_its_id_follows_its_own_txid() {
    // React Native stored a CPFP as one activity: the parent's txid as id, the child's as
    // txid. The apps update it from the child's payment today.
    let entry = || {
        let mut entry = app_made("parent", "child", PaymentType::Sent, 40_000, 300);
        entry.confirmed = false;
        entry.confirm_timestamp = None;
        entry.is_boosted = true;
        entry
    };
    let parent = || confirmed("parent", details(100_000, 59_700, Some(300)), 2_000);
    let child = || confirmed("child", details(59_700, 57_000, Some(2_700)), 2_100);
    let mut ends = Vec::new();
    for events in [
        vec![parent(), child()],
        vec![child(), parent()],
        vec![parent(), child(), parent(), child()],
        vec![
            received_event("parent", 100_000, 59_700, Some(300)),
            child(),
            event("parent", OnchainWalletEventKind::Reorged),
            event("parent", OnchainWalletEventKind::Evicted),
        ],
    ] {
        let (_dir, mut db) = new_db();
        db.insert_onchain_activity(&entry()).unwrap();
        db.add_tags(WALLET, "parent", &["rent".to_string()])
            .unwrap();
        let created = db.apply_onchain_wallet_events(WALLET, &events).unwrap();
        assert_eq!(created, Vec::<String>::new());
        // No activity was made for the parent, and the entry is the child's.
        assert!(db
            .get_activity_by_tx_id(WALLET, "parent")
            .unwrap()
            .is_none());
        let after = get(&db, "child");
        assert_eq!(after.id, "parent");
        assert!(after.confirmed && after.does_exist && after.is_boosted);
        assert_eq!(after.confirm_timestamp, Some(2_100));
        // The child's fee, as iOS stores it today, and the value React Native stored.
        assert_eq!((after.value, after.fee), (40_000, 2_700));
        assert_eq!(after.tx_type, PaymentType::Sent);
        assert_eq!(after.address, "bcrt1qstored");
        assert_eq!(db.get_tags(WALLET, "parent").unwrap(), ["rent"]);
        ends.push(state(&db, &["child"]));
    }
    assert!(ends.iter().all(|end| end == &ends[0]));

    // The same for an id a Lightning activity has, a blank txid and a block without a time.
    let (_dir, mut db) = new_db();
    let events = [
        received_event("", 0, 5_000, None),
        confirmed("zero", details(0, 5_000, None), 0),
    ];
    assert_eq!(
        db.apply_onchain_wallet_events(WALLET, &events).unwrap(),
        ["zero"]
    );
    assert_eq!(get(&db, "zero").confirm_timestamp, Some(1));
    assert!(db.apply_onchain_wallet_events(" ", &events).is_err());
}

#[test]
fn an_incoming_payment_react_native_boosted_stays_incoming() {
    let parent = || confirmed("parent", details(0, 50_000, None), 2_000);
    let child = || confirmed("child", details(50_000, 47_300, Some(2_700)), 2_100);
    let unconfirmed = || received_event("child", 50_000, 47_300, Some(2_700));
    for events in [
        vec![parent(), child()],
        vec![child(), parent()],
        vec![unconfirmed(), parent(), child(), unconfirmed(), child()],
        // Its child lost to another transaction, the batch is read again, and it is back.
        vec![
            unconfirmed(),
            replaced("child", &["other"]),
            unconfirmed(),
            child(),
        ],
    ] {
        let (_dir, mut db) = new_db();
        let mut entry = app_made("parent", "child", PaymentType::Received, 50_000, 3_000);
        entry.is_boosted = true;
        db.insert_onchain_activity(&entry).unwrap();
        db.apply_onchain_wallet_events(WALLET, &events).unwrap();
        let after = get(&db, "child");
        assert_eq!(after.id, "parent");
        assert_eq!(after.tx_type, PaymentType::Received);
        assert_eq!((after.value, after.fee), (50_000, 2_700));
        assert_eq!(after.address, "bcrt1qstored");
        assert!(after.confirmed);
    }
    // A transfer first seen by the account it pays is sent once the other one knows it.
    let (_dir, mut db) = new_db();
    let events = [
        received_event("transfer", 0, 10_000, None),
        confirmed("transfer", details(10_300, 10_000, Some(300)), 2_000),
    ];
    for _ in 0..2 {
        db.apply_onchain_wallet_events(WALLET, &events).unwrap();
        let after = get(&db, "transfer");
        // As ldk-node counts a payment to the wallet itself.
        assert_eq!((after.tx_type, after.value), (PaymentType::Sent, 0));
    }
}

#[test]
fn a_payment_first_seen_by_its_change_is_the_payment_in_the_end() {
    for change in [20_000, 60_000] {
        let (_dir, mut db) = new_db();
        let events = [
            received_event("paid", 0, change, None),
            confirmed("paid", details(change + 30_300, change, Some(300)), 2_000),
        ];
        for _ in 0..2 {
            db.apply_onchain_wallet_events(WALLET, &events).unwrap();
            let after = get(&db, "paid");
            assert_eq!((after.tx_type, after.value), (PaymentType::Sent, 30_000));
            assert_eq!(after.fee, 300);
            assert_eq!(after.address, THEIRS);
        }
    }
}

#[test]
fn a_payment_stays_sent_when_the_app_sees_only_its_change() {
    let paid = || received_event("paid", 70_000, 39_739, Some(261));
    let change_only = || confirmed("paid", details(0, 39_739, Some(261)), 2_000);
    for events in [
        vec![paid(), change_only()],
        vec![paid(), change_only(), paid(), change_only()],
    ] {
        let (_dir, mut db) = new_db();
        db.apply_onchain_wallet_events(WALLET, &events).unwrap();
        let after = get(&db, "paid");
        assert_eq!(after.tx_type, PaymentType::Sent);
        assert_eq!((after.value, after.fee), (30_000, 261));
        assert_eq!(after.address, THEIRS);
        assert!(after.confirmed && after.does_exist);
        let details = db.get_transaction_details(WALLET, "paid").unwrap().unwrap();
        assert_eq!(details.amount_sats, -30_261);
    }

    // One the app made, with no address and no details yet.
    let (_dir, mut db) = new_db();
    let mut entry = app_made("paid", "paid", PaymentType::Sent, 30_000, 261);
    entry.address = "Loading...".to_string();
    db.insert_onchain_activity(&entry).unwrap();
    db.apply_onchain_wallet_events(WALLET, &[change_only()])
        .unwrap();
    let after = get(&db, "paid");
    assert_eq!((after.tx_type, after.value), (PaymentType::Sent, 30_000));
    assert_eq!(after.address, "Loading...");
    assert!(db
        .get_transaction_details(WALLET, "paid")
        .unwrap()
        .is_none());
}

#[test]
fn coins_moved_from_an_address_type_turned_off_since_have_come_in() {
    let (_dir, mut db) = new_db();
    let mut moved = details(50_000, 49_700, Some(300));
    moved.address = None;
    let events = [
        received("moved", moved),
        confirmed("moved", details(0, 49_700, Some(300)), 2_000),
    ];
    db.apply_onchain_wallet_events(WALLET, &events[..1])
        .unwrap();
    let before = get(&db, "moved");
    assert_eq!((before.tx_type, before.value), (PaymentType::Sent, 0));
    // The second time is the batch read again after a crash.
    for events in [&events[1..], &events[..]] {
        db.apply_onchain_wallet_events(WALLET, events).unwrap();
        let after = get(&db, "moved");
        assert_eq!(
            (after.tx_type, after.value),
            (PaymentType::Received, 49_700)
        );
        assert_eq!(after.address, OURS);
        let details = db
            .get_transaction_details(WALLET, "moved")
            .unwrap()
            .unwrap();
        assert_eq!(details.amount_sats, 49_700);
    }
}

#[test]
fn a_replacement_takes_over_contact_and_tags_once_and_keeps_its_own() {
    let (_dir, mut db) = new_db();
    let mut old = app_made("old-id", "old", PaymentType::Sent, 40_000, 300);
    old.confirmed = false;
    old.confirm_timestamp = None;
    old.contact = Some("friend".to_string());
    old.is_boosted = true;
    db.insert_onchain_activity(&old).unwrap();
    db.add_tags(WALLET, "old-id", &["rent".to_string(), "flat".to_string()])
        .unwrap();

    let events = [
        received_event("new", 100_000, 59_000, Some(1_000)),
        received_event("other", 0, 5_000, None),
        // `gone` has no activity, and neither has `unknown`.
        replaced("old", &["new", "unknown"]),
        replaced("gone", &["other"]),
    ];
    db.apply_onchain_wallet_events(WALLET, &events).unwrap();
    let old = get(&db, "old");
    assert!(!old.does_exist && !old.is_boosted);
    let new = get(&db, "new");
    assert!(new.is_boosted && new.does_exist);
    assert_eq!(new.boost_tx_ids, ["old"]);
    assert_eq!(new.contact.as_deref(), Some("friend"));
    let mut tags = db.get_tags(WALLET, "new").unwrap();
    tags.sort();
    assert_eq!(tags, ["flat", "rent"]);
    assert_eq!(get(&db, "other").boost_tx_ids, ["gone"]);

    // The user changes the replacement, and the same events come again.
    db.remove_tags(WALLET, "new", &["flat".to_string()])
        .unwrap();
    db.apply_onchain_wallet_events(WALLET, &events).unwrap();
    let new = get(&db, "new");
    assert_eq!(new.boost_tx_ids, ["old"]);
    assert_eq!(db.get_tags(WALLET, "new").unwrap(), ["rent"]);

    // A replacement that has a contact keeps it.
    let (_dir, mut db) = new_db();
    let mut old = app_made("old-id", "old", PaymentType::Sent, 40_000, 300);
    old.contact = Some("friend".to_string());
    db.insert_onchain_activity(&old).unwrap();
    let mut new = app_made("new-id", "new", PaymentType::Sent, 40_000, 1_000);
    new.contact = Some("someone else".to_string());
    db.insert_onchain_activity(&new).unwrap();
    db.apply_onchain_wallet_events(WALLET, &[replaced("old", &["new"])])
        .unwrap();
    assert_eq!(get(&db, "new").contact.as_deref(), Some("someone else"));
    assert_eq!(get(&db, "new").boost_tx_ids, ["old"]);
}

#[test]
fn a_new_activity_takes_the_metadata_stored_before_it() {
    let (_dir, mut db) = new_db();
    db.add_pre_activity_metadata(&PreActivityMetadata {
        wallet_id: WALLET.to_string(),
        payment_id: OURS.to_string(),
        tags: vec!["invoice-12".to_string()],
        payment_hash: None,
        tx_id: None,
        address: Some(OURS.to_string()),
        is_receive: true,
        fee_rate: 0,
        is_transfer: false,
        channel_id: None,
        created_at: 900,
    })
    .unwrap();
    db.add_pre_activity_metadata(&PreActivityMetadata {
        wallet_id: WALLET.to_string(),
        payment_id: "sent".to_string(),
        tags: vec!["gift".to_string()],
        payment_hash: None,
        tx_id: Some("sent".to_string()),
        address: Some(THEIRS.to_string()),
        is_receive: false,
        fee_rate: 12,
        is_transfer: false,
        channel_id: None,
        created_at: 900,
    })
    .unwrap();
    db.apply_onchain_wallet_events(
        WALLET,
        &[
            received_event("in", 0, 50_000, None),
            received_event("sent", 100_000, 59_700, Some(300)),
        ],
    )
    .unwrap();
    assert_eq!(db.get_tags(WALLET, "in").unwrap(), ["invoice-12"]);
    assert_eq!(db.get_tags(WALLET, "sent").unwrap(), ["gift"]);
    assert_eq!(get(&db, "sent").fee_rate, 12);
}
