use super::*;

const FIRST: &[u8] = include_bytes!("../fixtures/registry-1.json");
const ROTATED: &[u8] = include_bytes!("../fixtures/registry-3.json");
const OWNER: &str = "tkrq8zmwb8a3m9k15csu3q17qmfgqnp9dskbrg9uq1rydpyxp7qy";

#[test]
fn test_shared_state_released_writer_preserves_contacts_blocks_and_history() {
    // Encrypted by the Bitkit 3.2 SDK after restoring the current backup.
    let exported = crate::read_legacy_paykit_backup(
        include_str!("../fixtures/current.hex").into(),
        OWNER.into(),
    )
    .unwrap();
    for (generation, registry, raw) in [
        (1, FIRST, include_str!("../fixtures/shared-1.hex")),
        (3, ROTATED, include_str!("../fixtures/shared-3.hex")),
    ] {
        let data = hex::decode(raw).unwrap();
        let current = snapshot(&[1; 32], OWNER, generation, Some(registry), Some(&data))
            .unwrap()
            .unwrap();
        assert!(
            current == exported,
            "snapshot mismatch at generation {generation}"
        );
        assert_eq!(current.contacts.len(), 1);
        assert_eq!(current.contacts[0].label.as_deref(), Some("Alex work"));
        assert_eq!(
            current.contacts[0].display_name.as_deref(),
            Some("Alex public")
        );
        assert_eq!(
            current.blocked_public_keys,
            [
                "7ir1ttte48bcp4zjychjyscicrwi1j34mtt91ptsafdbjmr8g9eo",
                "p37b3zjjsn5a9wj46uniud9x6uz1ifaspa6kphzr9x6c5ynomxao",
            ]
        );
        let [paid, pending] = &current.payment_attempts[..] else {
            panic!("expected two historical attempts")
        };
        use crate::LegacyPaykitPaymentOutcome::{Succeeded, Unresolved};
        assert!(matches!(paid.outcome, Succeeded));
        assert!(matches!(pending.outcome, Unresolved));
        let [receipt] = &current.receipts[..] else {
            panic!("expected the payment receipt")
        };
        assert_eq!(
            receipt.payment_request_id.as_ref(),
            Some(&paid.payment_request_id)
        );
        assert_eq!(receipt.receipt_id, "ddddaabb-1111-4222-8333-000000000001");
        assert_eq!(receipt.counterparty, current.contacts[0].public_key);
        let mut changed = data.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert!(matches!(
            snapshot(&[1; 32], OWNER, generation, Some(registry), Some(&changed)),
            Err(InvalidBackup)
        ));
        let mut trailing = data.clone();
        trailing.push(0);
        assert!(matches!(
            snapshot(&[1; 32], OWNER, generation, Some(registry), Some(&trailing)),
            Err(InvalidBackup)
        ));
        assert!(matches!(
            snapshot(&[1; 32], OWNER, generation + 1, Some(registry), Some(&data)),
            Err(IdentityMismatch)
        ));
        assert!(matches!(
            snapshot(&[1; 32], OWNER, generation, Some(registry), None),
            Err(LegacyPaykitBackupError::StateUnavailable)
        ));
    }
}

#[test]
fn test_shared_state_notes_automatic_payments_and_proofs() {
    let data = hex::decode(include_str!("../fixtures/shared-notes.hex")).unwrap();
    let backup = snapshot(&[1; 32], OWNER, 1, Some(FIRST), Some(&data)).unwrap();
    super::super::tests::assert_history(&backup.unwrap());
}

#[test]
fn test_shared_state_rotation_does_not_replace_or_lower_generation() {
    let first = hex::decode(include_str!("../fixtures/shared-1.hex")).unwrap();
    let rotated = hex::decode(include_str!("../fixtures/shared-3.hex")).unwrap();
    let read =
        |registry: Option<&[u8]>, blob: &[u8]| snapshot(&[1; 32], OWNER, 1, registry, Some(blob));
    assert!(matches!(read(None, &first), Ok(Some(_))));
    assert!(matches!(read(None, &rotated), Err(IdentityMismatch)));
    assert!(matches!(read(Some(ROTATED), &first), Err(IdentityMismatch)));
    assert!(matches!(read(Some(FIRST), &rotated), Err(IdentityMismatch)));
    let mut mixed: serde_json::Value = serde_json::from_slice(FIRST).unwrap();
    mixed["key_generation"] = serde_json::json!(3);
    let mixed = serde_json::to_vec(&mixed).unwrap();
    assert!(matches!(
        read(Some(&mixed), &rotated),
        Err(IdentityMismatch)
    ));
    assert!(matches!(
        snapshot(&[2; 32], OWNER, 1, None, Some(&first)),
        Err(InvalidBackup)
    ));
}
