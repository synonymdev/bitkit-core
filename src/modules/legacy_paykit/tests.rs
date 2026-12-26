use super::*;

// Synthetic SDK exports produced by the Bitkit 3.2 writer. They use the same
// identity and advance from an uploaded snapshot through a block and a rename.
const UPLOADED: &str = include_str!("fixtures/uploaded.hex");
const OVERLAP: &str = include_str!("fixtures/overlap.hex");
const CURRENT: &str = include_str!("fixtures/current.hex");
const NOTES: &str = include_str!("fixtures/notes.hex");
const ACCOUNT: &str = "tkrq8zmwb8a3m9k15csu3q17qmfgqnp9dskbrg9uq1rydpyxp7qy";
const SAVED: &str = "orhzqdiexwmi6iidktucgud63ufa5nwtsuzdxe176a8izd6jsqky";
const REMOVED: &str = "7ir1ttte48bcp4zjychjyscicrwi1j34mtt91ptsafdbjmr8g9eo";
const BLOCKED: &str = "p37b3zjjsn5a9wj46uniud9x6uz1ifaspa6kphzr9x6c5ynomxao";

#[test]
fn test_legacy_paykit_uploaded_and_current_contacts() {
    let snapshot = |input: &str| read_legacy_paykit_backup(input.into(), ACCOUNT.into()).unwrap();
    let uploaded = snapshot(UPLOADED);
    assert_eq!(uploaded.blocked_public_keys, [BLOCKED]);
    assert_eq!(uploaded.contacts.len(), 2);
    assert!(uploaded
        .contacts
        .iter()
        .any(|c| c.public_key == REMOVED && c.label.as_deref() == Some("Robin")));
    assert!(uploaded
        .contacts
        .iter()
        .any(|c| c.public_key == SAVED && c.label.as_deref() == Some("Alex")));
    assert!(uploaded.payment_attempts.is_empty());
    assert!(uploaded.receipts.is_empty());

    for (input, label) in [(OVERLAP, "Alex"), (CURRENT, "Alex work")] {
        let after = snapshot(input);
        assert_eq!(after.blocked_public_keys, [REMOVED, BLOCKED]);
        assert_eq!(after.contacts.len(), 1);
        assert_eq!(after.contacts[0].public_key, SAVED);
        assert_eq!(after.contacts[0].label.as_deref(), Some(label));
        assert_eq!(
            after.contacts[0].display_name.as_deref(),
            Some("Alex public")
        );
    }
}

#[test]
fn test_legacy_paykit_accounting_and_retrieved_receipt() {
    let backup = read_legacy_paykit_backup(CURRENT.into(), ACCOUNT.into()).unwrap();
    let [paid, unresolved] = &backup.payment_attempts[..] else {
        panic!("expected two attempts")
    };
    assert_eq!(paid.attempt_id, "ccccdddd-1111-4222-8333-000000000001");
    assert_eq!(
        paid.payment_request_id,
        "aaaabbbb-1111-4222-8333-000000000001"
    );
    assert_eq!(paid.counterparty, SAVED);
    assert_eq!(paid.amount, "12.34");
    assert_eq!(paid.asset, "usd");
    assert_eq!(paid.admitted_at, "2026-06-22T13:00:00Z");
    assert!(matches!(
        paid.outcome,
        LegacyPaykitPaymentOutcome::Succeeded
    ));
    assert_eq!(
        unresolved.payment_request_id,
        "aaaabbbb-1111-4222-8333-000000000002"
    );
    assert_eq!(
        unresolved.attempt_id,
        "ccccdddd-1111-4222-8333-000000000002"
    );
    assert!(matches!(
        unresolved.outcome,
        LegacyPaykitPaymentOutcome::Unresolved
    ));
    let [receipt] = &backup.receipts[..] else {
        panic!("expected one receipt")
    };
    assert_eq!(receipt.counterparty, SAVED);
    assert_eq!(receipt.receipt_id, "ddddaabb-1111-4222-8333-000000000001");
    assert_eq!(
        receipt.payment_request_id.as_ref(),
        Some(&paid.payment_request_id)
    );
    assert_eq!(receipt.payment_reference, "test-reference-1");
    assert_eq!(receipt.amount.as_ref(), Some(&paid.amount));
    assert_eq!(receipt.asset.as_ref(), Some(&paid.asset));
    assert_eq!(
        receipt.payment_endpoint_identifier.as_deref(),
        Some("btc-lightning-bolt11")
    );
    assert!(!receipt.prepared_locally);
}

/// What the released SDK wrote for a request paid by hand, a subscription paid
/// under an Allowance, a request sent and paid, and a request nobody paid. Then
/// what it has only proofs for: a period of a canceled subscription, two of a
/// running one whose third failed, a request paid in USDT, and the period after
/// the Allowance's. The request sent has a proof of its payer. One was declined.
pub(super) fn assert_history(backup: &LegacyPaykitBackup) {
    let attempts: Vec<_> = backup
        .payment_attempts
        .iter()
        .map(|a| {
            let (starts_at, ends_at) = (&a.period_starts_at, &a.period_ends_at);
            let period = starts_at.as_deref().zip(ends_at.as_deref());
            assert_eq!(starts_at.is_some(), ends_at.is_some());
            let request = a.payment_request_id.as_str();
            (request, period, a.is_automatic, a.note.as_deref())
        })
        .collect();
    let gym = "aaaabbbb-1111-4222-8333-000000000007";
    let coffee = "aaaabbbb-1111-4222-8333-000000000003";
    let [february, march, april, may] = [
        "2026-02-01T00:00:00Z",
        "2026-03-01T00:00:00Z",
        "2026-04-01T00:00:00Z",
        "2026-05-01T00:00:00Z",
    ];
    let [june, july, august] = [
        "2026-06-01T00:00:00Z",
        "2026-07-01T00:00:00Z",
        "2026-08-01T00:00:00Z",
    ];
    assert_eq!(
        attempts,
        [
            (
                "aaaabbbb-1111-4222-8333-000000000001",
                None,
                false,
                Some("Lunch last week")
            ),
            ("aaaabbbb-1111-4222-8333-000000000002", None, false, None),
            (coffee, Some((june, july)), true, Some("Coffee club")),
            (
                "aaaabbbb-1111-4222-8333-000000000008",
                Some((february, march)),
                false,
                Some("Magazine")
            ),
            (gym, Some((march, april)), false, Some("Gym")),
            (gym, Some((april, may)), false, Some("Gym")),
            (
                "aaaabbbb-1111-4222-8333-000000000006",
                None,
                false,
                Some("Old bill")
            ),
            (coffee, Some((july, august)), false, Some("Coffee club")),
        ]
    );
    let paid: Vec<_> = backup.payment_attempts[3..]
        .iter()
        .map(|a| {
            assert!(matches!(a.outcome, LegacyPaykitPaymentOutcome::Succeeded));
            assert_eq!(a.counterparty, backup.payment_attempts[0].counterparty);
            let amount = (a.amount.as_str(), a.asset.as_str());
            (a.attempt_id.as_str(), amount, a.admitted_at.as_str())
        })
        .collect();
    let price = ("0.0002", "btc");
    // Each went out only six days after it was written.
    assert_eq!(
        paid,
        [
            (
                "bbbbcccc-1111-4222-8333-000000000082",
                price,
                "2026-02-03T09:30:00Z"
            ),
            (
                "bbbbcccc-1111-4222-8333-000000000072",
                price,
                "2026-03-03T09:30:00Z"
            ),
            (
                "bbbbcccc-1111-4222-8333-000000000073",
                price,
                "2026-04-04T09:30:00Z"
            ),
            (
                "bbbbcccc-1111-4222-8333-000000000062",
                ("5.00", "usd"),
                "2026-04-11T09:30:00Z"
            ),
            (
                "bbbbcccc-1111-4222-8333-000000000033",
                price,
                "2026-07-06T09:30:00Z"
            ),
        ]
    );
    let receipts: Vec<_> = backup
        .receipts
        .iter()
        .map(|r| (r.prepared_locally, r.note.as_deref()))
        .collect();
    assert_eq!(
        receipts,
        [
            (false, Some("Lunch last week")),
            (true, Some("Concert tickets")),
        ]
    );
}

#[test]
fn test_legacy_paykit_notes_automatic_payments_and_proofs() {
    assert_history(&read_legacy_paykit_backup(NOTES.into(), ACCOUNT.into()).unwrap());
}

#[test]
fn test_legacy_paykit_unknown_mode_is_no_automatic_payment() {
    let mut bytes = hex::decode(NOTES).unwrap();
    let attempt = b"ccccdddd-1111-4222-8333-000000000003";
    let start = bytes.windows(attempt.len()).position(|w| w == attempt);
    let mode = start.unwrap() + attempt.len();
    assert_eq!(bytes[mode], 0);
    bytes[mode] = 2;
    let backup = read_legacy_paykit_backup(hex::encode(bytes), ACCOUNT.into()).unwrap();
    let changed = &backup.payment_attempts[2];
    assert_eq!(changed.attempt_id.as_bytes(), attempt);
    assert!(!changed.is_automatic);
    assert_eq!(changed.note.as_deref(), Some("Coffee club"));
}

#[test]
fn test_legacy_paykit_malformed_request_has_no_note() {
    let mut bytes = hex::decode(NOTES).unwrap();
    let after = |text: &[u8], from: usize, bytes: &[u8]| {
        let found = bytes[from..].windows(text.len()).position(|w| w == text);
        from + found.unwrap() + text.len()
    };
    // The kind follows the message twice, and then whether it was valid.
    let kind = b"paykit.payment_request";
    let message = after(b"Lunch last week", 0, &bytes);
    let first = after(kind, message, &bytes);
    let status = after(kind, first, &bytes);
    assert_eq!(bytes[status], 0);
    bytes[status] = 1;
    let backup = read_legacy_paykit_backup(hex::encode(bytes), ACCOUNT.into()).unwrap();
    assert_eq!(backup.payment_attempts[0].note, None);
    assert_eq!(backup.receipts[0].note, None);
    assert_eq!(
        backup.payment_attempts[2].note.as_deref(),
        Some("Coffee club")
    );
}

#[test]
fn test_legacy_paykit_leaves_out_invalid_and_replaced_proofs() {
    let bytes = hex::decode(NOTES).unwrap();
    let proof = b"bbbbcccc-1111-4222-8333-000000000062";
    let start = bytes.windows(proof.len()).position(|w| w == proof).unwrap();
    // The app and the kind precede the message, and the status follows it.
    let app = b"\x06bitkit\x14paykit.payment_proof";
    let before = bytes[..start].windows(app.len()).rposition(|w| w == app);
    let end = bytes[start..].windows(2).position(|w| w == b"}}").unwrap();
    let status = start + end + 2;
    // The state went through a restore, which left it to be sent again.
    assert_eq!(bytes[status], 5);
    let payments_with = |at: usize, value: &[u8]| {
        let mut bytes = bytes.clone();
        bytes[at..at + value.len()].copy_from_slice(value);
        let backup = read_legacy_paykit_backup(hex::encode(bytes), ACCOUNT.into());
        backup.unwrap().payment_attempts
    };
    let all = || payments_with(status, &[5]);
    let mut others = all();
    others.retain(|a| a.attempt_id.as_bytes() != proof);
    assert_eq!(others.len() + 1, all().len());
    // It was paid before the first try to send it.
    for sent in [0, 1, 2, 3] {
        assert!(payments_with(status, &[sent]) == all(), "{sent}");
    }
    for void in [4, 6] {
        assert!(payments_with(status, &[void]) == others, "{void}");
    }
    assert!(payments_with(before.unwrap() + 1, b"server") == others);
    // One that can't be read changes nothing else.
    assert!(payments_with(start, b"no ID") == others);
    assert!(payments_with(start + proof.len(), b" ") == others);
}

/// The apps save the payments by ID and can read two copies of the state: an
/// older one, which has the proof but not yet the outcome, and a newer one.
#[test]
fn test_legacy_paykit_payment_has_the_same_id_in_two_copies() {
    let bytes = hex::decode(NOTES).unwrap();
    let read = |bytes: &[u8]| {
        let backup = read_legacy_paykit_backup(hex::encode(bytes), ACCOUNT.into());
        backup.unwrap().payment_attempts
    };
    let newer = read(&bytes);
    // One paid by hand, and one an Allowance paid.
    for (index, is_automatic) in [(0, false), (2, true)] {
        let id = newer[index].attempt_id.as_bytes();
        let start = bytes.windows(id.len()).position(|w| w == id).unwrap() + id.len();
        // The status follows the time.
        let status = start + bytes[start..].iter().position(|b| *b == b'Z').unwrap() + 1;
        assert_eq!(bytes[status], 3);
        let mut older = bytes.clone();
        older[status] = 2;
        let older = read(&older);
        let ids = |payments: &[LegacyPaykitPaymentAttempt]| -> Vec<_> {
            payments.iter().map(|a| a.attempt_id.clone()).collect()
        };
        assert_eq!(ids(&older), ids(&newer));
        let paid = &older[index];
        assert!(matches!(
            paid.outcome,
            LegacyPaykitPaymentOutcome::Succeeded
        ));
        assert_eq!(paid.admitted_at, "2026-06-22T09:30:00Z");
        assert_eq!(paid.is_automatic, is_automatic);
    }
}

fn modified_backup(
    text: &str,
    index: usize,
    replacement: &str,
) -> Result<LegacyPaykitBackup, LegacyPaykitBackupError> {
    let mut bytes = hex::decode(CURRENT).unwrap();
    let pos = bytes
        .windows(text.len())
        .enumerate()
        .filter(|(_, bytes)| *bytes == text.as_bytes())
        .nth(index)
        .unwrap()
        .0;
    bytes[pos..pos + replacement.len()].copy_from_slice(replacement.as_bytes());
    read_legacy_paykit_backup(hex::encode(bytes), ACCOUNT.into())
}

#[test]
fn test_legacy_paykit_rejects_mixed_identity_or_damaged_accounting() {
    // Both payer scopes precede the identity record. The receipt recipient comes last.
    for index in 0..4 {
        assert!(matches!(
            modified_backup(ACCOUNT, index, PEER),
            Err(IdentityMismatch)
        ));
    }
    assert!(matches!(
        modified_backup("12.34", 0, "-"),
        Err(InvalidBackup)
    ));
}

#[test]
fn test_legacy_paykit_skips_only_the_invalid_receipt() {
    let mut expected = read_legacy_paykit_backup(CURRENT.into(), ACCOUNT.into()).unwrap();
    expected.receipts.clear();
    let backup = modified_backup("btc-lightning-bolt11", 0, "?").unwrap();
    assert!(backup == expected);
}

#[test]
fn test_legacy_paykit_excludes_invalid_receipt_details() {
    let bytes = hex::decode(CURRENT).unwrap();
    let check = |edit: fn(&mut archive::Received<'_>)| {
        let mut history = archive::read(&bytes).unwrap().receipts;
        edit(&mut history.received[0]);
        assert!(receipts::read(history, ACCOUNT).is_empty());
    };
    check(|r| r.payment.reference = "bad\nreference");
    check(|r| r.amount = Some(("-1", "usd")));
    check(|r| r.receipt_id = "bad");
    check(|r| r.payment.request = Some("bad"));
    check(|r| r.app = "!");
    check(|r| r.retrieved_at = "invalid date");
    check(|r| r.issuer = ACCOUNT);
}

#[test]
fn test_legacy_paykit_uses_saved_receipts_independently_of_delivery() {
    let expected = read_legacy_paykit_backup(CURRENT.into(), ACCOUNT.into()).unwrap();
    for (text, occurrence) in [
        ("paykit.receipt_access", 0),
        ("test-reference-1", 1),
        ("sha256:", 0),
    ] {
        assert!(modified_backup(text, occurrence, "x").unwrap() == expected);
    }
}

const OWNER: &str = "aihfhgdfshrj8nz9ofo7khayc1mgcqa4wrrdjahs5tmgo4pna3iy";
const PEER: &str = "a53kaica1hg81a3znuj6szbw469h84jpwsg8gifuxgmpujfx8k3y";
const TIME: &str = "2026-10-12T13:45:00Z";

// Minimal positional records let individual negative cases change just one field.
fn sample(owner: Option<&str>, peers: &[(&str, u32)], contacts: &[&str]) -> Vec<u8> {
    let peers = peers
        .iter()
        .map(|(key, state)| (0_u8, key, state, [0_u8; 8]))
        .collect::<Vec<_>>();
    let contacts = contacts
        .iter()
        .map(|key| (key, Some("local"), 0_u8, 0_u8, TIME, TIME, [0_u8; 4]))
        .collect::<Vec<_>>();
    let record = (
        2_u32,
        0_u8,
        0_u8,
        2_u32,
        Some((owner, TIME)),
        peers,
        contacts,
        [0_u8; 16],
    );
    let mut bytes = [0_u8; 1024];
    postcard::to_slice(&record, &mut bytes).unwrap().to_vec()
}

fn read(bytes: &[u8]) -> Result<LegacyPaykitBackup, LegacyPaykitBackupError> {
    read_legacy_paykit_backup(hex::encode(bytes), OWNER.into())
}

#[test]
fn test_legacy_paykit_requires_matching_identity() {
    for owner in [None, Some(PEER)] {
        assert!(matches!(
            read(&sample(owner, &[], &[])),
            Err(IdentityMismatch)
        ));
    }
    let input = hex::encode(sample(Some(OWNER), &[], &[]));
    assert!(matches!(
        read_legacy_paykit_backup(input.clone(), "bad".into()),
        Err(IdentityMismatch)
    ));
    let backup = read_legacy_paykit_backup(input, format!("pubky{OWNER}")).unwrap();
    assert!(backup.contacts.is_empty());
    assert!(backup.blocked_public_keys.is_empty());
}

#[test]
fn test_legacy_paykit_requires_complete_matching_envelope() {
    let original = sample(Some(OWNER), &[(PEER, 4)], &[PEER]);
    assert!(read(&original).is_ok());
    for end in 0..original.len() {
        assert!(
            matches!(read(&original[..end]), Err(InvalidBackup)),
            "{end}"
        );
    }
    let mut bytes = original.clone();
    bytes.push(0);
    assert!(matches!(read(&bytes), Err(InvalidBackup)));
    let mut bytes = original.clone();
    bytes[3] = 1;
    assert!(matches!(read(&bytes), Err(InvalidBackup)));
    let mut bytes = original;
    bytes[0] = 3;
    assert!(matches!(read(&bytes), Err(UnsupportedVersion)));
    for bad in ["", "0", "xx"] {
        assert!(matches!(
            read_legacy_paykit_backup(bad.into(), OWNER.into()),
            Err(InvalidBackup)
        ));
    }
}

#[test]
fn test_legacy_paykit_block_takes_precedence_over_membership() {
    let blocked = read(&sample(Some(OWNER), &[(PEER, 4)], &[PEER])).unwrap();
    assert_eq!(blocked.blocked_public_keys, [PEER]);
    assert!(blocked.contacts.is_empty());
    let linked = read(&sample(Some(OWNER), &[(PEER, 2)], &[])).unwrap();
    assert!(linked.contacts.is_empty());
    assert!(linked.blocked_public_keys.is_empty());
    let saved = read(&sample(Some(OWNER), &[], &[PEER])).unwrap();
    assert_eq!(saved.contacts.len(), 1);
    assert_eq!(saved.contacts[0].public_key, PEER);
    assert_eq!(saved.contacts[0].label.as_deref(), Some("local"));
}

#[test]
fn test_legacy_paykit_rejects_ambiguous_contact_or_block() {
    for bytes in [
        sample(Some(OWNER), &[(PEER, 4), (PEER, 2)], &[PEER]),
        sample(Some(OWNER), &[(PEER, 5)], &[PEER]),
        sample(Some(OWNER), &[("bad", 4)], &[PEER]),
        sample(Some(OWNER), &[], &[PEER, PEER]),
        sample(Some(OWNER), &[], &[OWNER]),
        sample(Some(OWNER), &[], &[&format!("pubky{PEER}")]),
    ] {
        assert!(matches!(read(&bytes), Err(InvalidBackup)));
    }
}

#[test]
fn test_legacy_paykit_discarded_state_is_fully_consumed() {
    let raw = &[1_u8, 2, 3][..];
    let key = pubky::PublicKey::try_from_z32(PEER).unwrap();
    let auth = (
        1_u8,
        "authorization",
        &key,
        &key,
        "static",
        1_u64,
        "signature",
    );
    let peer = (Some(auth), PEER, 4_u32, [0_u8; 8]);
    let link = (PEER, Some(raw), Some(raw), Some(0_u32), 1_u64, TIME);
    let outbound = (
        0_u64,
        PEER,
        "bitkit",
        "message",
        "{}",
        0_u32,
        0_u32,
        TIME,
        TIME,
        [0_u8; 4],
        Some(("destination", raw)),
    );
    let cursor = (PEER, "example.org", 1_u64);
    let packet = (PEER, 1_u64, 0_u64, raw, Some(cursor), TIME);
    let intake = (PEER, 1_u64, vec![packet], Some(0_u64));
    let archive = (
        [2_u8, 0, 0, 2],
        Some((Some(OWNER), TIME)),
        vec![peer],
        [0_u8; 5],
        vec![link],
        vec![outbound],
        [0_u8; 5],
        [1_u8, 0, 0],
        vec![cursor],
        vec![intake],
    );
    let mut buf = [0_u8; 2048];
    let bytes = postcard::to_slice(&archive, &mut buf).unwrap();
    let backup = read(bytes).unwrap();
    assert!(backup.contacts.is_empty());
    assert_eq!(backup.blocked_public_keys, [PEER]);
    assert!(backup.payment_attempts.is_empty());
    assert!(backup.receipts.is_empty());
    assert!(matches!(
        read(&bytes[..bytes.len() - 1]),
        Err(InvalidBackup)
    ));
}

#[test]
fn test_legacy_paykit_nonterminal_outcomes_are_unresolved() {
    use archive::ExecutionStatus::*;
    for status in [Prepared, Submitted, Unknown] {
        assert!(matches!(
            LegacyPaykitPaymentOutcome::from(status),
            LegacyPaykitPaymentOutcome::Unresolved
        ));
    }
    assert!(matches!(
        LegacyPaykitPaymentOutcome::from(Failed),
        LegacyPaykitPaymentOutcome::Failed
    ));
}

#[test]
fn test_legacy_paykit_prepared_receipt_has_only_display_fields() {
    let receipt = "ddddaabb-1111-4222-8333-000000000001";
    let event = "ddddeeff-1111-4222-8333-000000000001";
    let issued = |reference| {
        (
            PEER,
            "bitkit",
            receipt,
            event,
            reference,
            [0_u8; 3],
            Some(("0.2", "btc")),
            "old location",
            "ciphertext",
            "unused access JSON",
            [0_u8; 2],
            TIME,
            TIME,
            [0_u8; 3],
        )
    };
    let archive = (
        [2_u8, 0, 0, 2],
        Some((Some(OWNER), TIME)),
        [0_u8; 12],
        vec![issued(""), issued("reference"), issued("reference")],
        [0_u8; 5],
    );
    let mut buf = [0_u8; 2048];
    let backup = read(postcard::to_slice(&archive, &mut buf).unwrap()).unwrap();
    let [summary] = &backup.receipts[..] else {
        panic!("expected one summary")
    };
    assert!(summary.prepared_locally);
    assert_eq!(summary.receipt_id, receipt);
    assert_eq!(summary.payment_reference, "reference");
    assert_eq!(summary.amount.as_deref(), Some("0.2"));
    assert!(backup.payment_attempts.is_empty());
}
