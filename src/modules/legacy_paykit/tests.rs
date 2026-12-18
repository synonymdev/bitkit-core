use super::*;

// Synthetic SDK exports produced by the Bitkit 3.2 writer. They use the same
// identity and advance from an uploaded snapshot through a block and a rename.
const UPLOADED: &str = include_str!("fixtures/uploaded.hex");
const OVERLAP: &str = include_str!("fixtures/overlap.hex");
const CURRENT: &str = include_str!("fixtures/current.hex");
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

#[test]
fn test_legacy_paykit_rejects_mixed_identity_or_damaged_evidence() {
    let bytes = hex::decode(CURRENT).unwrap();
    let mutated = |text: &str, index: usize, replacement: &str| {
        let mut input = bytes.clone();
        let pos = input
            .windows(text.len())
            .enumerate()
            .filter(|(_, bytes)| *bytes == text.as_bytes())
            .nth(index)
            .unwrap()
            .0;
        input[pos..pos + replacement.len()].copy_from_slice(replacement.as_bytes());
        read_legacy_paykit_backup(hex::encode(input), ACCOUNT.into())
    };
    // Both payer scopes precede the identity record. The receipt recipient comes last.
    for index in [0, 1, 2, 3] {
        assert!(matches!(
            mutated(ACCOUNT, index, PEER),
            Err(IdentityMismatch)
        ));
    }
    for index in [0, 1, 2] {
        assert!(matches!(
            mutated("test-reference-1", index, "z"),
            Err(InvalidBackup)
        ));
    }
    for index in [0, 1] {
        assert!(matches!(mutated("sha256:", index, "x"), Err(InvalidBackup)));
    }
    assert!(matches!(
        mutated("btc-lightning-bolt11", 0, "btc-lightning-bolt1?"),
        Err(InvalidBackup)
    ));
    assert!(matches!(mutated("12.34", 0, "-"), Err(InvalidBackup)));
}

#[test]
fn test_legacy_paykit_decodes_receipt_json_before_matching_canonical_records() {
    use sha2::{Digest, Sha256};

    let bytes = hex::decode(CURRENT).unwrap();
    let backup = archive::read(&bytes).unwrap();
    let raw = backup.receipts.stream[0].json;
    let digest = backup.receipts.dedup[0].payload_hash;
    let encode = |text: &str| {
        let mut buffer = [0_u8; 1024];
        postcard::to_slice(text, &mut buffer).unwrap().to_vec()
    };
    let replace = |input: &mut Vec<u8>, old: &str, new: &str| {
        let old = encode(old);
        let offset = input.windows(old.len()).position(|v| v == old).unwrap();
        input.splice(offset..offset + old.len(), encode(new));
    };
    let read = |data: &[u8]| read_legacy_paykit_backup(hex::encode(data), ACCOUNT.into());
    for (old, new) in [
        ("/", r"\/"),
        ("bitkit", r"\u0062itkit"),
        ("paykit.receipt_access", r"paykit.\u0072eceipt_access"),
        ("ddddeeff", "DDDDEEFF"),
        (r#""receipt_id":"ddddaabb"#, r#""receipt_id":"DDDDAABB"#),
        ("aaaabbbb", "AAAABBBB"),
        ("test-reference-1", r"test-\u0072eference-1"),
    ] {
        let edited = raw.replace(old, new);
        assert!(raw != edited);
        let mut data = bytes.clone();
        replace(&mut data, raw, &edited);
        assert!(matches!(read(&data), Err(InvalidBackup)));
        let hash = format!("sha256:{:x}", Sha256::digest(edited.as_bytes()));
        replace(&mut data, digest, &hash);
        let imported = read(&data).unwrap();
        let [receipt] = &imported.receipts[..] else {
            panic!("expected one retrieved receipt");
        };
        assert_eq!(receipt.receipt_id, "ddddaabb-1111-4222-8333-000000000001");
        assert_eq!(receipt.payment_reference, "test-reference-1");
        assert_eq!(
            receipt.payment_request_id.as_deref(),
            Some("aaaabbbb-1111-4222-8333-000000000001")
        );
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
    let location = format!("/pub/paykit/v0/private/receipts/{receipt}");
    let access = serde_json::json!({
        "version": 1, "kind": "paykit.receipt_access", "app_id": "bitkit",
        "event_id": event, "receipt_id": receipt,
        "payment_reference": "reference", "location": location,
        "key": "A".repeat(43)
    })
    .to_string();
    let issued = (
        PEER,
        "bitkit",
        receipt,
        event,
        "reference",
        [0_u8; 3],
        Some(("0.2", "btc")),
        location,
        "ciphertext",
        access,
        [0_u8; 2],
        TIME,
        TIME,
        [0_u8; 3],
    );
    let archive = (
        [2_u8, 0, 0, 2],
        Some((Some(OWNER), TIME)),
        [0_u8; 12],
        vec![issued],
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
