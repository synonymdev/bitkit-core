use bitcoin::absolute::LockTime;
use bitcoin::consensus::encode::VarInt;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::{Message, Secp256k1};
use bitcoin::sighash::{EcdsaSighashType, SighashCache};
use bitcoin::{
    ecdsa, transaction, Amount, OutPoint, Script, ScriptBuf, Sequence, Transaction, TxIn, TxOut,
    Witness,
};
use swap_common::onchain::spend_vsize;

use super::{keys, PubkySwapError};

/// Upper bound including the change output and a maximum-length low-S signature.
pub(super) fn vsize(redeem_script: &Script, destination: &Script, change: &Script) -> u64 {
    let dest_prefix = VarInt(destination.len() as u64).size() as u64;
    let change_len = change.len() as u64;
    // spend_vsize counts one byte for the destination script length.
    spend_vsize(redeem_script, destination, true)
        + (dest_prefix - 1)
        + 8
        + VarInt(change_len).size() as u64
        + change_len
}

fn output(script: &Script, sats: u64) -> Result<TxOut, PubkySwapError> {
    let value = Amount::from_sat(sats);
    if script.is_empty() || script.is_op_return() || value < script.minimal_non_dust() {
        return Err(PubkySwapError::invalid("unspendable or dust claim output"));
    }
    Ok(TxOut {
        value,
        script_pubkey: script.to_owned(),
    })
}

/// Pay the exact quoted amount. Replacements can spend only the wallet's change on fees.
#[allow(clippy::too_many_arguments)]
pub(super) fn build(
    outpoint: OutPoint,
    lock_sat: u64,
    redeem_script: &Script,
    destination: &Script,
    delivered_sat: u64,
    change: &Script,
    fee_sat: u64,
    keys: &keys::SwapKeys,
) -> Result<Transaction, PubkySwapError> {
    if lock_sat > Amount::MAX_MONEY.to_sat() || fee_sat == 0 {
        return Err(PubkySwapError::invalid("invalid claim value or fee"));
    }
    let change_sat = lock_sat
        .checked_sub(delivered_sat)
        .and_then(|reserve| reserve.checked_sub(fee_sat))
        .ok_or_else(|| PubkySwapError::invalid("claim exceeds the lockup"))?;
    let mut outputs = vec![output(destination, delivered_sat)?];
    if change_sat != 0 {
        outputs.push(output(change, change_sat)?);
    }
    let mut tx = Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: outpoint,
            script_sig: ScriptBuf::new(),
            sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
            witness: Witness::new(),
        }],
        output: outputs,
    };
    let digest = SighashCache::new(&tx)
        .p2wsh_signature_hash(
            0,
            redeem_script,
            Amount::from_sat(lock_sat),
            EcdsaSighashType::All,
        )
        .map_err(PubkySwapError::invalid)?;
    let signature = Secp256k1::signing_only().sign_ecdsa(
        &Message::from_digest(digest.to_byte_array()),
        &keys.claim_key,
    );
    let witness = &mut tx.input[0].witness;
    witness.push_ecdsa_signature(&ecdsa::Signature::sighash_all(signature));
    witness.push(keys.preimage);
    witness.push([1]);
    witness.push(redeem_script.as_bytes());
    Ok(tx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::consensus::serialize;
    use bitcoin::hashes::sha256d;
    use bitcoin::{Txid, WPubkeyHash};
    use swap_common::htlc::build_htlc_script;
    use swap_common::onchain::extract_preimage;

    const LOCK: u64 = 23_000;
    const DELIVERED: u64 = 20_000;

    struct Fixture {
        keys: keys::SwapKeys,
        script: ScriptBuf,
        destination: ScriptBuf,
        change: ScriptBuf,
        outpoint: OutPoint,
    }

    impl Fixture {
        fn new() -> Self {
            let keys = keys::swap_keys(
                "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
                None,
                &[7; 32],
            )
            .unwrap();
            Self {
                script: build_htlc_script(
                    &keys.payment_hash,
                    &keys.claim_pubkey,
                    &keys.claim_pubkey,
                    1_000_000,
                ),
                keys,
                destination: ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([1; 20])),
                change: ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([2; 20])),
                outpoint: OutPoint::new(Txid::from_byte_array([3; 32]), 1),
            }
        }

        fn claim(&self, delivered: u64, fee: u64) -> Result<Transaction, PubkySwapError> {
            build(
                self.outpoint,
                LOCK,
                &self.script,
                &self.destination,
                delivered,
                &self.change,
                fee,
                &self.keys,
            )
        }

        // Encode BIP143 independently of the signing path for this one-input SIGHASH_ALL spend.
        fn valid_signature(&self, tx: &Transaction) -> bool {
            let input = &tx.input[0];
            let sig = ecdsa::Signature::from_slice(&input.witness[0]).unwrap();
            assert_eq!(sig.sighash_type, EcdsaSighashType::All);
            let mut data = serialize(&tx.version);
            data.extend(sha256d::Hash::hash(&serialize(&self.outpoint)).to_byte_array());
            data.extend(sha256d::Hash::hash(&serialize(&input.sequence)).to_byte_array());
            data.extend(serialize(&self.outpoint));
            data.extend(serialize(&self.script));
            data.extend(LOCK.to_le_bytes());
            data.extend(serialize(&input.sequence));
            let outputs: Vec<u8> = tx.output.iter().flat_map(serialize).collect();
            data.extend(sha256d::Hash::hash(&outputs).to_byte_array());
            data.extend(serialize(&tx.lock_time));
            data.extend(1u32.to_le_bytes());
            let msg = Message::from_digest(sha256d::Hash::hash(&data).to_byte_array());
            Secp256k1::verification_only()
                .verify_ecdsa(&msg, &sig.signature, &self.keys.claim_pubkey.inner)
                .is_ok()
        }
    }

    #[test]
    fn replacements_reduce_only_wallet_change_and_sign_every_output() {
        let f = Fixture::new();
        let original = f.claim(DELIVERED, 400).unwrap();
        let replacement = f.claim(DELIVERED, 900).unwrap();
        let final_claim = f.claim(DELIVERED, LOCK - DELIVERED).unwrap();
        assert_ne!(original.compute_txid(), replacement.compute_txid());
        assert_eq!(original.output[1].value.to_sat(), 2_600);
        assert_eq!(replacement.output[1].value.to_sat(), 2_100);
        assert_eq!(original.output[1].script_pubkey, f.change);
        assert_eq!(replacement.output[1].script_pubkey, f.change);
        assert_eq!(final_claim.output.len(), 1);
        for tx in [&original, &replacement, &final_claim] {
            assert_eq!(tx.input.len(), 1);
            assert_eq!(tx.input[0].previous_output, f.outpoint);
            assert!(tx.is_explicitly_rbf());
            assert_eq!(tx.output[0].value.to_sat(), DELIVERED);
            assert_eq!(tx.output[0].script_pubkey, f.destination);
            assert!(tx.vsize() as u64 <= vsize(&f.script, &f.destination, &f.change));
            assert!(f.valid_signature(tx));
            assert_eq!(tx.input[0].witness.len(), 4);
            assert_eq!(&tx.input[0].witness[2], &[1]);
            assert_eq!(&tx.input[0].witness[3], f.script.as_bytes());
            assert_eq!(
                extract_preimage(tx, &f.outpoint, &f.keys.payment_hash),
                Some(f.keys.preimage)
            );
            for index in 0..tx.output.len() {
                let mut altered = tx.clone();
                altered.output[index].value -= Amount::ONE_SAT;
                assert!(!f.valid_signature(&altered));
            }
        }
    }

    #[test]
    fn refuses_dust_overspending_and_arithmetic_overflow() {
        let f = Fixture::new();
        let dust_limit = f.change.minimal_non_dust().to_sat();
        let at_limit = LOCK - DELIVERED - dust_limit;
        assert!(f.claim(DELIVERED, at_limit).is_ok());
        assert!(f.claim(DELIVERED, at_limit + 1).is_err());
        assert!(f
            .claim(f.destination.minimal_non_dust().to_sat() - 1, 400)
            .is_err());
        assert!(f.claim(DELIVERED, LOCK - DELIVERED + 1).is_err());
        assert!(f.claim(DELIVERED, 0).is_err());
        assert!(f.claim(u64::MAX, 1).is_err());
        assert!(f.claim(DELIVERED, u64::MAX).is_err());
    }
}
