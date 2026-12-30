#[cfg(test)]
mod tests {
    #![allow(clippy::print_stdout)]

    use super::super::implementation::{
        broadcast_raw_tx, onchain_to_bdk_network, run_account_info_blocking,
        LegacyRnNativeSegwitRecoverySpendable,
    };
    use super::super::synced_wallet::AddressIndex as BdkAddressIndex;
    use crate::modules::onchain::{AccountType, AddressType, BitcoinAddressValidator};
    use crate::modules::scanner::NetworkType;
    use crate::onchain::types::{LegacyRnCloseRecoverySweepPreview, WordCount};
    use crate::onchain::{BroadcastError, SweepError};
    use bdk_wallet::{KeychainKind, Wallet};
    use bitcoin::bip32::Xpub;
    use bitcoin::consensus::deserialize;
    use bitcoin::{Address as BdkAddress, ScriptBuf, Transaction, TxOut};
    use bitcoin::{Network, NetworkKind};
    use serde_json::{json, Value};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::str::FromStr;
    use std::sync::{Arc, Mutex};
    use std::thread;

    fn legacy_rn_recovery_script(
        mnemonic_phrase: &str,
        network: Network,
        purpose: u32,
        index: u32,
        is_change: bool,
        bip39_passphrase: Option<&str>,
    ) -> Result<(String, ScriptBuf), SweepError> {
        let scripts = BitcoinAddressValidator::legacy_rn_p2wpkh_from_selected_purpose_script_map(
            mnemonic_phrase,
            index + 1,
            network,
            bip39_passphrase,
        )?;
        let coin_type = if network == Network::Bitcoin { 0 } else { 1 };
        let derivation_path = format!(
            "m/{}'/{}'/0'/{}/{}",
            purpose,
            coin_type,
            if is_change { 1 } else { 0 },
            index
        );
        let script = scripts
            .into_iter()
            .find_map(|(script, path)| {
                if path == derivation_path {
                    Some(ScriptBuf::from_bytes(script))
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                SweepError::SweepFailed(format!(
                    "Failed to derive legacy RN recovery script {}",
                    derivation_path
                ))
            })?;

        Ok((derivation_path, script))
    }

    fn legacy_rn_recovery_address(
        mnemonic_phrase: &str,
        network: Network,
        purpose: u32,
        index: u32,
        is_change: bool,
        bip39_passphrase: Option<&str>,
    ) -> Result<String, SweepError> {
        let (derivation_path, script) = legacy_rn_recovery_script(
            mnemonic_phrase,
            network,
            purpose,
            index,
            is_change,
            bip39_passphrase,
        )?;
        let address = BdkAddress::from_script(&script, onchain_to_bdk_network(network.into()))
            .map_err(|e| {
                SweepError::SweepFailed(format!(
                    "Failed to encode legacy RN recovery address {}: {}",
                    derivation_path, e
                ))
            })?;
        Ok(address.to_string())
    }

    fn legacy_rn_recovery_sweep_preview(
        mnemonic_phrase: &str,
        network: Network,
        purpose: u32,
        derivation_index: u32,
        is_change: bool,
        amount: u64,
        destination_address: &str,
        fee_rate_sats_per_vbyte: Option<u32>,
        bip39_passphrase: Option<&str>,
    ) -> Result<LegacyRnCloseRecoverySweepPreview, SweepError> {
        let (derivation_path, script_pubkey) = legacy_rn_recovery_script(
            mnemonic_phrase,
            network,
            purpose,
            derivation_index,
            is_change,
            bip39_passphrase,
        )?;
        let spendable = LegacyRnNativeSegwitRecoverySpendable {
            derivation_path,
            txid: "0101010101010101010101010101010101010101010101010101010101010101".to_string(),
            vout: 0,
            output: TxOut {
                value: bitcoin::Amount::from_sat(amount),
                script_pubkey,
            },
        };

        BitcoinAddressValidator::build_legacy_rn_native_segwit_recovery_sweep_tx(
            mnemonic_phrase,
            &[spendable],
            network,
            destination_address,
            fee_rate_sats_per_vbyte,
            bip39_passphrase,
        )
    }

    #[test]
    fn test_address_types() {
        let test_cases = vec![
            (
                "1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN2",
                AddressType::P2PKH,
                "Legacy",
            ),
            (
                "3J98t1WpEZ73CNmQviecrnyiWrnqRhWNLy",
                AddressType::P2SH,
                "SegWit",
            ),
            (
                "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4",
                AddressType::P2WPKH,
                "Native SegWit",
            ),
            (
                "bc1pt2a0lztpd6ejcswsxaw3n5l56jvf0yu0ah6fcapgqfs7hx9fyf0sufnaej",
                AddressType::P2TR,
                "Taproot",
            ),
        ];

        for (address, expected_type, expected_common) in test_cases {
            let result = BitcoinAddressValidator::validate_address(address).unwrap();
            assert_eq!(result.address_type, expected_type);
            assert_eq!(result.address_type.common_name(), expected_common);
            println!("Address Type: {}", result.address_type.common_name());
        }
    }

    #[test]
    fn test_valid_mainnet_addresses() {
        let test_cases = vec![
            "1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN2",
            "3J98t1WpEZ73CNmQviecrnyiWrnqRhWNLy",
            "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4",
        ];

        for address in test_cases {
            let result = BitcoinAddressValidator::validate_address(address);
            assert!(result.is_ok());
            assert_eq!(result.unwrap().network, NetworkType::Bitcoin);
        }
    }

    #[test]
    fn test_valid_testnet_addresses() {
        let test_cases = vec![
            "n31ZLqqyfoYu4fjd16u7ZQaSqgGfrmw8wC",
            "2N2BF5jm57eetVzT4DhxFak2rVpQuFHkyF3",
            "tb1q7hau47t3mflfne784w8wdupu6wga0k3dgpquzr",
        ];

        for address in test_cases {
            let result = BitcoinAddressValidator::validate_address(address);
            assert!(result.is_ok());
            assert_eq!(result.unwrap().network, NetworkType::Testnet);
        }
    }

    #[test]
    fn test_invalid_addresses() {
        let test_cases = vec![
            "1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN3",
            "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7",
            "1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVO0",
        ];

        for address in test_cases {
            assert!(BitcoinAddressValidator::validate_address(address).is_err());
        }
    }

    #[test]
    fn test_generate_mnemonic() {
        // Test default word count (should be 12 words)
        let mnemonic = BitcoinAddressValidator::genenerate_mnemonic(None).unwrap();
        assert_eq!(mnemonic.split_whitespace().count(), 12);

        // Test with 24 words
        let mnemonic =
            BitcoinAddressValidator::genenerate_mnemonic(Some(WordCount::Words24)).unwrap();
        assert_eq!(mnemonic.split_whitespace().count(), 24);
    }

    #[test]
    fn test_derive_bitcoin_address() {
        // Use the standard test mnemonic
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

        // Test P2PKH (Legacy) address derivation
        let path = "m/44'/0'/0'/0/0";
        let result = BitcoinAddressValidator::derive_bitcoin_address(
            mnemonic,
            Some(path),
            Some(Network::Bitcoin),
            None,
        )
        .unwrap();

        assert_eq!(result.address, "1LqBGSKuX5yYUonjxT5qGfpUsXKYYWeabA");
        assert_eq!(result.path, path);

        // Test P2WPKH (Native SegWit) address derivation
        let path = "m/84'/0'/0'/0/0";
        let result = BitcoinAddressValidator::derive_bitcoin_address(
            mnemonic,
            Some(path),
            Some(Network::Bitcoin),
            None,
        )
        .unwrap();

        assert_eq!(result.address, "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu");
        assert_eq!(result.path, path);

        // Test P2SH-WPKH address derivation
        let path = "m/49'/0'/0'/0/0";
        let result = BitcoinAddressValidator::derive_bitcoin_address(
            mnemonic,
            Some(path),
            Some(Network::Bitcoin),
            None,
        )
        .unwrap();

        assert_eq!(result.address, "37VucYSaXLCAsxYyAPfbSi9eh4iEcbShgf");
        assert_eq!(result.path, path);
    }

    #[test]
    fn test_derive_bitcoin_addresses() {
        // Use the standard test mnemonic
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let base_path = "m/84'/0'/0'";

        // Test deriving multiple addresses
        let result = BitcoinAddressValidator::derive_bitcoin_addresses(
            mnemonic,
            Some(base_path),
            Some(Network::Bitcoin),
            None,
            None,
            None,
            Some(3),
        )
        .unwrap();

        // Check count and correct paths
        assert_eq!(result.addresses.len(), 3);
        assert_eq!(result.addresses[0].path, "m/84'/0'/0'/0/0");
        assert_eq!(result.addresses[1].path, "m/84'/0'/0'/0/1");
        assert_eq!(result.addresses[2].path, "m/84'/0'/0'/0/2");

        // Verify first address matches expected
        assert_eq!(
            result.addresses[0].address,
            "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu"
        );

        // Test change addresses derivation
        let result = BitcoinAddressValidator::derive_bitcoin_addresses(
            mnemonic,
            Some(base_path),
            Some(Network::Bitcoin),
            None,
            Some(true),
            None,
            Some(2),
        )
        .unwrap();

        // Check change addresses use correct paths
        assert_eq!(result.addresses.len(), 2);
        assert_eq!(result.addresses[0].path, "m/84'/0'/0'/1/0");
        assert_eq!(result.addresses[1].path, "m/84'/0'/0'/1/1");

        // Test with custom start index
        let result = BitcoinAddressValidator::derive_bitcoin_addresses(
            mnemonic,
            Some(base_path),
            Some(Network::Bitcoin),
            None,
            None,
            Some(5),
            Some(2),
        )
        .unwrap();

        assert_eq!(result.addresses.len(), 2);
        assert_eq!(result.addresses[0].path, "m/84'/0'/0'/0/5");
        assert_eq!(result.addresses[1].path, "m/84'/0'/0'/0/6");
    }

    #[test]
    fn test_derive_onchain_descriptor() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let result = BitcoinAddressValidator::derive_onchain_descriptor(
            mnemonic,
            Network::Bitcoin,
            None,
            AccountType::NativeSegwit,
            0,
        )
        .unwrap();

        assert!(result.starts_with("wpkh([73c5da0a/84'/0'/0']xpub"));
        assert!(result.ends_with("/0/*)"));

        let wallet = Wallet::create_single(result.clone())
            .network(bitcoin::Network::Bitcoin)
            .create_wallet_no_persist()
            .unwrap();
        let address = wallet.peek_address(KeychainKind::External, 0);
        assert_eq!(
            address.address.to_string(),
            "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu"
        );
    }

    #[test]
    fn test_derive_onchain_descriptor_uses_test_coin_type_and_xpub_for_regtest() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let result = BitcoinAddressValidator::derive_onchain_descriptor(
            mnemonic,
            Network::Regtest,
            None,
            AccountType::NativeSegwit,
            0,
        )
        .unwrap();

        assert!(result.contains("/84'/1'/0']xpub"));

        // BDK validates regtest descriptors with tpub; the exported descriptor
        // keeps xpub while retaining the test coin type in the origin path.
        let xpub = result
            .split("]xpub")
            .nth(1)
            .and_then(|suffix| suffix.split('/').next())
            .map(|suffix| format!("xpub{}", suffix))
            .unwrap();
        let mut testnet_xpub = Xpub::from_str(&xpub).unwrap();
        testnet_xpub.network = NetworkKind::Test;
        let regtest_descriptor = result.replace(&xpub, &testnet_xpub.to_string());

        let wallet = Wallet::create_single(regtest_descriptor.clone())
            .network(bitcoin::Network::Regtest)
            .create_wallet_no_persist()
            .unwrap();
        let address = wallet.peek_address(KeychainKind::External, 0);
        assert_eq!(
            address.address.to_string(),
            "bcrt1q6rz28mcfaxtmd6v789l9rrlrusdprr9pz3cppk"
        );
    }

    #[test]
    fn test_legacy_rn_recovery_uses_selected_address_type_key_as_p2wpkh_address() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let recovery_address_44 =
            legacy_rn_recovery_address(mnemonic, Network::Regtest, 44, 0, false, None).unwrap();
        let recovery_address_49 =
            legacy_rn_recovery_address(mnemonic, Network::Regtest, 49, 0, false, None).unwrap();
        assert_eq!(
            recovery_address_44,
            "bcrt1q8gk5z3dy7zv9ywe7synlrk58elz4hrnegvpv6m"
        );
        assert_eq!(
            recovery_address_49,
            "bcrt1q8zt37uunpakpg8vh0tz06jnj0jz5jddnkjxx8c"
        );
    }

    #[test]
    fn test_legacy_rn_recovery_sweep_signs_selected_address_type_p2wpkh_output() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let destination_address =
            legacy_rn_recovery_address(mnemonic, Network::Regtest, 44, 1, false, None).unwrap();
        let preview = legacy_rn_recovery_sweep_preview(
            mnemonic,
            Network::Regtest,
            49,
            0,
            false,
            100_000,
            &destination_address,
            Some(2),
            None,
        )
        .unwrap();

        let tx: Transaction = deserialize(&hex::decode(&preview.tx_hex).unwrap()).unwrap();
        assert_eq!(preview.total_amount, 100_000);
        assert_eq!(preview.outputs_count, 1);
        assert_eq!(preview.estimated_fee, preview.estimated_vsize * 2);
        assert_eq!(
            preview.amount_after_fees,
            preview.total_amount - preview.estimated_fee
        );
        assert_eq!(tx.input.len(), 1);
        assert_eq!(tx.output.len(), 1);
        assert_eq!(tx.output[0].value.to_sat(), preview.amount_after_fees);
        assert_eq!(tx.weight().to_vbytes_ceil(), preview.estimated_vsize);
        assert!(!tx.input[0].witness.is_empty());
    }

    #[test]
    fn test_legacy_rn_recovery_sweep_respects_explicit_zero_fee_rate() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let destination_address =
            legacy_rn_recovery_address(mnemonic, Network::Regtest, 44, 1, false, None).unwrap();
        let preview = legacy_rn_recovery_sweep_preview(
            mnemonic,
            Network::Regtest,
            44,
            0,
            false,
            100_000,
            &destination_address,
            Some(0),
            None,
        )
        .unwrap();

        let tx: Transaction = deserialize(&hex::decode(&preview.tx_hex).unwrap()).unwrap();
        assert_eq!(preview.estimated_fee, 0);
        assert_eq!(preview.amount_after_fees, preview.total_amount);
        assert_eq!(tx.output[0].value.to_sat(), preview.total_amount);
    }

    #[test]
    fn test_derive_private_key() {
        // Use the standard test mnemonic
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

        // Test for P2WPKH path
        let path = "m/84'/0'/0'/0/0";
        let private_key = BitcoinAddressValidator::derive_private_key(
            mnemonic,
            Some(path),
            Some(Network::Bitcoin),
            None,
        )
        .unwrap();

        assert_eq!(
            private_key,
            "KyZpNDKnfs94vbrwhJneDi77V6jF64PWPF8x5cdJb8ifgg2DUc9d"
        );

        // Test for P2PKH path
        let path = "m/44'/0'/0'/0/0";
        let private_key = BitcoinAddressValidator::derive_private_key(
            mnemonic,
            Some(path),
            Some(Network::Bitcoin),
            None,
        )
        .unwrap();

        assert_eq!(
            private_key,
            "L4p2b9VAf8k5aUahF1JCJUzZkgNEAqLfq8DDdQiyAprQAKSbu8hf"
        );
    }

    #[test]
    fn test_validate_mnemonic() {
        let valid_mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        assert!(BitcoinAddressValidator::validate_mnemonic(valid_mnemonic).is_ok());

        let invalid_mnemonic = "invalid word sequence that is not valid";
        assert!(BitcoinAddressValidator::validate_mnemonic(invalid_mnemonic).is_err());
    }

    #[test]
    fn test_is_valid_bip39_word() {
        assert!(BitcoinAddressValidator::is_valid_bip39_word("abandon"));
        assert!(BitcoinAddressValidator::is_valid_bip39_word("ABANDON"));
        assert!(!BitcoinAddressValidator::is_valid_bip39_word("notaword"));
    }

    #[test]
    fn test_get_bip39_suggestions() {
        let suggestions = BitcoinAddressValidator::get_bip39_suggestions("ab", 5);
        assert!(!suggestions.is_empty());
        assert!(suggestions.contains(&"abandon".to_string()));
        assert!(suggestions.len() <= 5);
    }

    #[test]
    fn test_get_bip39_wordlist() {
        let wordlist = BitcoinAddressValidator::get_bip39_wordlist();
        assert_eq!(wordlist.len(), 2048);
        assert!(wordlist.contains(&"abandon".to_string()));
        assert!(wordlist.contains(&"zoo".to_string()));
    }

    #[test]
    fn test_mnemonic_entropy_conversion() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let entropy = BitcoinAddressValidator::mnemonic_to_entropy(mnemonic).unwrap();
        assert_eq!(entropy.len(), 16);

        let recovered_mnemonic = BitcoinAddressValidator::entropy_to_mnemonic(&entropy).unwrap();
        assert_eq!(mnemonic, recovered_mnemonic);
    }

    #[test]
    fn test_mnemonic_to_seed() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

        let seed1 = BitcoinAddressValidator::mnemonic_to_seed(mnemonic, None).unwrap();
        assert_eq!(seed1.len(), 64);

        let seed2 =
            BitcoinAddressValidator::mnemonic_to_seed(mnemonic, Some("passphrase")).unwrap();
        assert_eq!(seed2.len(), 64);

        assert_ne!(seed1, seed2);
    }

    const REGTEST_ELECTRUM_URL: &str = "ssl://fulcrum.bitkit.stag0.blocktank.to:18484";

    #[tokio::test]
    #[ignore]
    async fn test_check_sweepable_balances_no_utxos() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let electrum_url = REGTEST_ELECTRUM_URL;

        let result = BitcoinAddressValidator::check_sweepable_balances(
            mnemonic,
            Network::Regtest,
            None,
            electrum_url,
        )
        .await;

        assert!(result.is_ok());
        let balances = result.unwrap();
        assert_eq!(balances.legacy_balance, 0);
        assert_eq!(balances.p2sh_balance, 0);
        assert_eq!(balances.taproot_balance, 0);
        assert_eq!(balances.total_balance, 0);
        assert_eq!(balances.legacy_utxos_count, 0);
        assert_eq!(balances.p2sh_utxos_count, 0);
        assert_eq!(balances.taproot_utxos_count, 0);
        assert_eq!(balances.total_utxos_count, 0);
    }

    #[tokio::test]
    #[ignore]
    async fn test_check_sweepable_balances_invalid_electrum_url() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let invalid_url = "invalid://url";

        let result = BitcoinAddressValidator::check_sweepable_balances(
            mnemonic,
            Network::Regtest,
            None,
            invalid_url,
        )
        .await;

        assert!(result.is_err());
    }

    #[test]
    fn test_check_sweepable_balances_invalid_mnemonic() {
        let invalid_mnemonic = "invalid mnemonic phrase";
        let electrum_url = REGTEST_ELECTRUM_URL;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(BitcoinAddressValidator::check_sweepable_balances(
            invalid_mnemonic,
            Network::Regtest,
            None,
            electrum_url,
        ));

        assert!(result.is_err());
        match result.unwrap_err() {
            crate::onchain::SweepError::InvalidMnemonic => {}
            crate::onchain::SweepError::SweepFailed(_) => {}
            _ => {}
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_prepare_sweep_transaction_no_utxos() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let electrum_url = REGTEST_ELECTRUM_URL;
        let destination = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4"; // Regtest address

        let result = BitcoinAddressValidator::prepare_sweep_transaction(
            mnemonic,
            Network::Regtest,
            None,
            electrum_url,
            destination,
            None,
        )
        .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            crate::onchain::SweepError::NoUtxosFound => {}
            _ => panic!("Expected NoUtxosFound error"),
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_prepare_sweep_transaction_invalid_electrum_url() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let invalid_url = "invalid://url";
        let destination = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";

        let result = BitcoinAddressValidator::prepare_sweep_transaction(
            mnemonic,
            Network::Regtest,
            None,
            invalid_url,
            destination,
            None,
        )
        .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    #[ignore]
    async fn test_prepare_sweep_transaction_invalid_destination_address() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let electrum_url = REGTEST_ELECTRUM_URL;
        let invalid_destination = "invalid-address";

        let result = BitcoinAddressValidator::prepare_sweep_transaction(
            mnemonic,
            Network::Regtest,
            None,
            electrum_url,
            invalid_destination,
            None,
        )
        .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            crate::onchain::SweepError::SweepFailed(msg)
                if msg.contains("Invalid destination address") => {}
            _ => panic!("Expected invalid destination address error"),
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_broadcast_sweep_transaction_invalid_psbt() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let electrum_url = REGTEST_ELECTRUM_URL;
        let invalid_psbt = "invalid-base64-psbt";

        let result = BitcoinAddressValidator::broadcast_sweep_transaction(
            invalid_psbt,
            mnemonic,
            Network::Regtest,
            None,
            electrum_url,
        )
        .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            crate::onchain::SweepError::SweepFailed(msg)
                if msg.contains("Failed to decode PSBT") => {}
            _ => panic!("Expected PSBT decode error"),
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_broadcast_sweep_transaction_invalid_electrum_url() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let invalid_url = "invalid://url";
        let dummy_psbt = "cHNidP8BAH0CAAAAASu6BAgAAAAAGXapFGDDrd5by2g1111wz6DkNzqotA8jAQAAAAD9////AgAAAAAB6kQAAAAAGXapFNDrd5by2g1111wz6DkNzqotA8jAQAAAAD9////AAAAAAEBIICWmAAAAAAZAAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5fYGFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6e3x9fn+AgYKDhIWGh4iJiouMjY6PkJGSk5SVlpeYmZqbnJ2en6ChoqOkpaanqKmqq6ytrq+wsbKztLW2t7i5uru8vb6/wMHCw8TFxsfIycrLzM3Oz9DR0tPU1dbX2Nna29zd3t/g4eLj5OXm5+jp6uvs7e7v8PHy8/T19vf4+fr7/P3+/wAAAAD/////AQAAAAAAAAAAAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSYnKCkqKywtLi8wMTIzNDU2Nzg5Ojs8PT4/QEFCQ0RFRkdISUpLTE1OT1BRUlNUVVZXWFlaW1xdXl9gYWJjZGVmZ2hpamtsbW5vcHFyc3R1dnd4eXp7fH1+f4CBgoOEhYaHiImKi4yNjo+QkZKTlJWWl5iZmpucnZ6foKGio6SlpqeoqaqrrK2ur7CxsrO0tba3uLm6u7y9vr/AwcLDxMXGx8jJysvMzc7P0NHS09TV1tfY2drb3N3e3+Dh4uPk5ebn6Onq6+zt7u/w8fLz9PX29/j5+vv8/f7/";

        let result = BitcoinAddressValidator::broadcast_sweep_transaction(
            dummy_psbt,
            mnemonic,
            Network::Regtest,
            None,
            invalid_url,
        )
        .await;

        assert!(result.is_err());
    }

    #[test]
    fn test_prepare_sweep_transaction_parameter_validation() {
        let invalid_mnemonic = "invalid mnemonic phrase";
        let electrum_url = REGTEST_ELECTRUM_URL;
        let destination = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(BitcoinAddressValidator::prepare_sweep_transaction(
            invalid_mnemonic,
            Network::Regtest,
            None,
            electrum_url,
            destination,
            None,
        ));

        assert!(result.is_err());
        match result.unwrap_err() {
            crate::onchain::SweepError::InvalidMnemonic => {}
            crate::onchain::SweepError::SweepFailed(_) => {}
            _ => {}
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_sweep_success() {
        // Requires: funded mnemonic on regtest with UTXOs in legacy/p2sh/taproot addresses
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let electrum_url = REGTEST_ELECTRUM_URL;
        let destination = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";

        let balances = BitcoinAddressValidator::check_sweepable_balances(
            mnemonic,
            Network::Regtest,
            None,
            electrum_url,
        )
        .await
        .expect("Failed to check balances");

        assert!(
            balances.total_balance > 0,
            "Mnemonic must be funded to run this test"
        );

        let preview = BitcoinAddressValidator::prepare_sweep_transaction(
            mnemonic,
            Network::Regtest,
            None,
            electrum_url,
            destination,
            Some(1),
        )
        .await
        .expect("Failed to prepare sweep");

        assert!(preview.total_amount > 0);
        assert!(preview.estimated_fee > 0);
        assert!(preview.amount_after_fees > 0);
        assert!(preview.utxos_count > 0);

        let result = BitcoinAddressValidator::broadcast_sweep_transaction(
            &preview.psbt,
            mnemonic,
            Network::Regtest,
            None,
            electrum_url,
        )
        .await
        .expect("Failed to broadcast sweep");

        assert!(!result.txid.is_empty());
        assert!(result.amount_swept > 0);
        assert!(result.fee_paid > 0);
    }

    /// A local Electrum URL nothing listens on, so connecting fails at once.
    fn refused_electrum_url() -> String {
        // Port 1 (tcpmux) is reserved; nothing listens on it on macOS or the Linux
        // CI runners, so loopback refuses it at once. A port picked from
        // `bind(":0")` and dropped could be taken by a parallel mock server.
        "tcp://127.0.0.1:1".to_string()
    }

    const GUARD_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

    // The blocking work of these calls runs through `ffi_guard::run_blocking`.
    // Its own error must come back unchanged, not wrapped as a task failure.
    #[tokio::test]
    async fn test_broadcast_raw_tx_keeps_the_electrum_error_of_its_blocking_task() {
        use crate::modules::onchain::broadcast_raw_tx;
        use crate::modules::onchain::BroadcastError;

        let transaction = Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn::default()],
            output: vec![TxOut {
                value: bitcoin::Amount::from_sat(1_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        let serialized = hex::encode(bitcoin::consensus::serialize(&transaction));

        let result = tokio::time::timeout(
            GUARD_TEST_TIMEOUT,
            broadcast_raw_tx(serialized, &refused_electrum_url()),
        )
        .await
        .expect("broadcast_raw_tx returns");

        match result.unwrap_err() {
            BroadcastError::ElectrumError { error_details } => assert!(
                error_details.starts_with("Failed to connect to Electrum: "),
                "unexpected details: {error_details}"
            ),
            other => panic!("Expected ElectrumError, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_sweep_calls_keep_the_error_of_their_blocking_task() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let url = refused_electrum_url();

        let balances = tokio::time::timeout(
            GUARD_TEST_TIMEOUT,
            BitcoinAddressValidator::check_sweepable_balances(
                mnemonic,
                Network::Regtest,
                None,
                &url,
            ),
        )
        .await
        .expect("check_sweepable_balances returns");
        let scan = tokio::time::timeout(
            GUARD_TEST_TIMEOUT,
            BitcoinAddressValidator::scan_legacy_rn_native_segwit_recovery_funds(
                mnemonic,
                Network::Regtest,
                &url,
                1,
                None,
            ),
        )
        .await
        .expect("scan_legacy_rn_native_segwit_recovery_funds returns");

        for error in [balances.unwrap_err(), scan.unwrap_err()] {
            match error {
                SweepError::SweepFailed(details) => assert!(
                    details.starts_with("Failed to connect to Electrum: "),
                    "the task's own error was replaced: {details}"
                ),
                other => panic!("Expected SweepFailed, got: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn test_account_info_blocking_keeps_the_task_result() {
        use crate::modules::onchain::AccountInfoError;

        let ok = run_account_info_blocking("probe", || Ok::<u8, AccountInfoError>(7)).await;
        assert_eq!(ok.unwrap(), 7);

        let err = run_account_info_blocking("probe", || {
            Err::<u8, _>(AccountInfoError::InvalidTxid {
                error_details: "own".to_string(),
            })
        })
        .await;
        assert!(matches!(
            err,
            Err(AccountInfoError::InvalidTxid { error_details }) if error_details == "own"
        ));
    }

    #[test]
    fn test_broadcast_raw_tx_invalid_hex() {
        use crate::modules::onchain::broadcast_raw_tx;
        use crate::modules::onchain::BroadcastError;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(broadcast_raw_tx(
            "not_valid_hex".to_string(),
            "ssl://electrum.blockstream.info:60002",
        ));

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            BroadcastError::InvalidHex { .. }
        ));
    }

    #[test]
    fn test_broadcast_raw_tx_invalid_tx_data() {
        use crate::modules::onchain::broadcast_raw_tx;
        use crate::modules::onchain::BroadcastError;

        let rt = tokio::runtime::Runtime::new().unwrap();
        // Valid hex but not a valid transaction
        let result = rt.block_on(broadcast_raw_tx(
            "deadbeef".to_string(),
            "ssl://electrum.blockstream.info:60002",
        ));

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            BroadcastError::InvalidTransaction { .. }
        ));
    }

    #[test]
    fn test_decode_and_compute_txid_legacy_returns_canonical_txid() {
        use super::super::implementation::decode_and_compute_txid;

        // Bitcoin block 170 transaction (Satoshi -> Hal Finney), a legacy
        // (non-segwit) transaction with a well-known txid.
        let raw_hex = "0100000001c997a5e56e104102fa209c6a852dd90660a20b2d9c352423edce25857fcd3704000000004847304402204e45e16932b8af514961a1d3a1a25fdf3f4f7732e9d624c6c61548ab5fb8cd410220181522ec8eca07de4860a4acdd12909d831cc56cbbac4622082221a8768d1d0901ffffffff0200ca9a3b00000000434104ae1a62fe09c5f51b13905f07f06b99a2f7159b2225f374cd378d71302fa28414e7aab37397f554a7df5f142c21c1b7303b8a0626f1baded5c72a704f7e6cd84cac00286bee0000000043410411db93e1dcdb8a016b49840f8c53bc1eb68a382e97b1482ecad7b148a6909a5cb2e0eaddfb84ccf9744464f82e160bfa9b8b64f9d4c03f999b8643f656b412a3ac00000000";
        let expected_txid = "f4184fc596403b9d638783cf57adfe4c75c605f6356fbc91338530e9831e9e16";

        let (_bytes, txid) = decode_and_compute_txid(raw_hex).expect("valid legacy tx");
        assert_eq!(txid.to_string(), expected_txid);
    }

    #[test]
    fn test_decode_and_compute_txid_segwit_returns_txid_not_wtxid() {
        use super::super::implementation::decode_and_compute_txid;
        use bitcoin::absolute::LockTime;
        use bitcoin::consensus::serialize;
        use bitcoin::{OutPoint, Sequence, TxIn, Txid, Witness};

        // Build a transaction carrying witness data so that its txid (serialized
        // without witness) and wtxid (serialized with witness) diverge.
        let mut witness = Witness::new();
        witness.push([0x30u8; 72]); // dummy signature
        witness.push([0x02u8; 33]); // dummy pubkey

        let prev_txid =
            Txid::from_str("4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b")
                .unwrap();

        let tx = Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: LockTime::from_consensus(0),
            input: vec![TxIn {
                previous_output: OutPoint {
                    txid: prev_txid,
                    vout: 0,
                },
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness,
            }],
            output: vec![TxOut {
                value: bitcoin::Amount::from_sat(10_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };

        // A witness-bearing transaction must have distinct txid and wtxid.
        assert_ne!(
            tx.compute_txid().to_string(),
            tx.compute_wtxid().to_string()
        );

        let raw_hex = hex::encode(serialize(&tx));
        let (_bytes, txid) = decode_and_compute_txid(&raw_hex).expect("valid segwit tx");
        assert_eq!(txid, tx.compute_txid());
        assert_ne!(txid.to_string(), tx.compute_wtxid().to_string());
    }

    #[test]
    fn test_is_already_known_broadcast_error_accepts_known_responses() {
        use super::super::implementation::is_already_known_broadcast_error;

        let cases = [
            "already in block chain",
            "already in blockchain",
            "already in mempool",
            "already-in-block-chain",
            "already-in-mempool",
            "txn-already-known",
            "transaction already exists",
            // Case-insensitive and embedded in a larger server message.
            "Transaction already in block chain",
            "TXN-ALREADY-KNOWN",
            "Broadcast failed: Electrum server error: {\"code\":-27,\"message\":\"transaction already in block chain\"}",
            "sendrawtransaction RPC error: transaction already in mempool",
        ];

        for case in cases {
            assert!(
                is_already_known_broadcast_error(case),
                "expected already-known match for: {case}"
            );
        }
    }

    #[test]
    fn test_is_already_known_broadcast_error_rejects_unrelated_errors() {
        use super::super::implementation::is_already_known_broadcast_error;

        let cases = [
            "bad-txns-inputs-missingorspent",
            "min relay fee not met",
            "scriptsig-not-pushonly",
            "bad-txns-in-belowout",
            "Failed to connect to Electrum: connection refused",
            "dust",
            "",
        ];

        for case in cases {
            assert!(
                !is_already_known_broadcast_error(case),
                "unexpected already-known match for: {case}"
            );
        }
    }

    enum BroadcastAnswer {
        HangUp,
        Garbage,
        Refuse(&'static str),
    }

    /// Answers one broadcast per connection and counts them. The last answer repeats.
    fn start_fake_broadcast_electrum(
        answers: Vec<BroadcastAnswer>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let received = Arc::new(Mutex::new(Vec::new()));
        let methods = received.clone();
        thread::spawn(move || {
            for (index, stream) in listener.incoming().enumerate() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let Some((id, method)) = read_electrum_request(&mut reader) else {
                    continue;
                };
                methods.lock().unwrap().push(method);
                match answers.get(index).or(answers.last()).unwrap() {
                    BroadcastAnswer::HangUp => stream.shutdown(Shutdown::Both).unwrap(),
                    BroadcastAnswer::Garbage => {
                        writeln!(stream, "<html>already in mempool</html>").unwrap()
                    }
                    BroadcastAnswer::Refuse(reason) => writeln!(
                        stream,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -26, "message": reason },
                        })
                    )
                    .unwrap(),
                }
            }
        });
        (format!("tcp://{addr}"), received)
    }

    fn raw_test_transaction() -> String {
        use bitcoin::{absolute::LockTime, consensus::serialize, OutPoint, Sequence, TxIn};

        hex::encode(serialize(&Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::null(),
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Default::default(),
            }],
            output: vec![TxOut {
                value: bitcoin::Amount::from_sat(10_000),
                script_pubkey: ScriptBuf::new(),
            }],
        }))
    }

    #[tokio::test]
    async fn test_broadcast_with_a_lost_reply_is_not_sent_again() {
        // A resend would reach the refusal, and a transaction that may be out would look refused.
        for (lost, cause) in [
            (BroadcastAnswer::HangUp, "EOF"),
            (BroadcastAnswer::Garbage, "expected value"),
        ] {
            let (url, received) = start_fake_broadcast_electrum(vec![
                lost,
                BroadcastAnswer::Refuse("min relay fee not met"),
            ]);

            let error = broadcast_raw_tx(raw_test_transaction(), &url)
                .await
                .expect_err("no usable reply");

            assert_eq!(
                *received.lock().unwrap(),
                ["blockchain.transaction.broadcast"]
            );
            let BroadcastError::ElectrumError { error_details } = error else {
                panic!("unexpected error: {error:?}");
            };
            assert!(
                error_details.starts_with("Broadcast failed: ")
                    && !error_details.contains("Electrum server error"),
                "{error_details}"
            );
            assert!(error_details.contains(cause), "{error_details}");
        }
    }

    #[tokio::test]
    async fn test_broadcast_names_a_failed_tls_handshake() {
        // The client greets the server when it connects, so the handshake fails there, before
        // the transaction is sent.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert!(stream.read(&mut [0; 1024]).unwrap() > 0);
            stream.write_all(b"this is not TLS\n").unwrap();
            let _ = stream.read_to_end(&mut Vec::new());
        });

        let error = broadcast_raw_tx(raw_test_transaction(), &format!("ssl://localhost:{port}"))
            .await
            .expect_err("not a TLS server");

        let BroadcastError::ElectrumError { error_details } = error else {
            panic!("unexpected error: {error:?}");
        };
        assert!(
            error_details.starts_with("Failed to connect to Electrum: ")
                && error_details.contains("corrupt message"),
            "{error_details}"
        );
    }

    #[tokio::test]
    async fn test_broadcast_of_a_known_transaction_succeeds() {
        let (url, _) =
            start_fake_broadcast_electrum(vec![BroadcastAnswer::Refuse("txn-already-known")]);
        let (_, txid) =
            crate::onchain::implementation::decode_and_compute_txid(&raw_test_transaction())
                .unwrap();

        let sent = broadcast_raw_tx(raw_test_transaction(), &url).await;

        assert_eq!(sent.unwrap(), txid.to_string());
    }

    #[tokio::test]
    async fn test_refused_broadcast_keeps_the_servers_reason() {
        let (url, received) =
            start_fake_broadcast_electrum(vec![BroadcastAnswer::Refuse("min relay fee not met")]);

        let error = broadcast_raw_tx(raw_test_transaction(), &url)
            .await
            .expect_err("the server refused");

        assert_eq!(
            *received.lock().unwrap(),
            ["blockchain.transaction.broadcast"]
        );
        let BroadcastError::ElectrumError { error_details } = error else {
            panic!("unexpected error: {error:?}");
        };
        assert!(
            error_details.starts_with("Broadcast failed: Electrum server error: "),
            "{error_details}"
        );
        assert!(
            error_details.contains("min relay fee not met"),
            "{error_details}"
        );
    }

    // ========================================================================
    // Account Info Tests
    // ========================================================================

    const ACCOUNT_INFO_ELECTRUM_URL: &str = "ssl://fulcrum.bitkit.stag0.blocktank.to:18484";

    const TEST_TPUB: &str = "tpubDDWohsp5dx2iMJ9N7iHbgAEDhH4BJB9NWW1fEW3yA3AFNDREmpzteCXNqppMLUmKFY5q5e3PXtS5CuqWCQbYcGhpPqYAgQSYdwknW9J6sQv";
    const TEST_UPUB: &str = "upub5DWPhYKrgLiETEmgLykymFzBK6gXUNvkE67HLSEh5zcWNRdx2Hxd8HypxaDaK1p62a1kXwe9eBcV3pGm7yEpHh4ebrspSoer4x8Ko29egtv";
    const TEST_VPUB: &str = "vpub5ZgC33hDPuhHSDYrGeoi685MKtdAUB3pkS4rarJ5dv3RABneKLCbhJu2FNfcajo1GukBAwEMBXZWvU7fykTeyKEJrgV6E6NC7BZ3jzp3ffp";

    const TEST_LEGACY_ADDR: &str = "mixttbUXpVWVpx3qHh7KUiVnxWiNxL2uu9";
    const TEST_P2SH_ADDR: &str = "2N7mA1KBJX8iprzzoFjcbkY1Z2WRZ3bjnsK";
    const TEST_REGTEST_BECH32_ADDR: &str = "bcrt1qj2gz3meule5mc4r4knv65vjds3g88rlxs0jlmq";
    const TEST_TESTNET_BECH32_ADDR: &str = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";

    #[derive(Clone, Copy)]
    enum FakeAddressInfoElectrum {
        Empty,
        MalformedUtxos,
        MalformedHistory,
        DisconnectAfterTip,
    }

    fn start_fake_address_info_electrum(scenario: FakeAddressInfoElectrum) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            // A client that reconnects after a bad answer waits for `server.version` on the
            // new connection before it lets go of the old one, so every connection is served.
            for stream in listener.incoming().flatten() {
                thread::spawn(move || handle_fake_address_info_electrum(stream, scenario));
            }
        });
        format!("tcp://{}", addr)
    }

    fn handle_fake_address_info_electrum(mut stream: TcpStream, scenario: FakeAddressInfoElectrum) {
        let read_stream = stream.try_clone().unwrap();
        let mut reader = BufReader::new(read_stream);
        let header_hex = "00".repeat(80);

        if !write_electrum_method_response(
            &mut reader,
            &mut stream,
            "blockchain.headers.subscribe",
            json!({
                "height": 100,
                "hex": header_hex,
            }),
        ) {
            return;
        }

        if matches!(scenario, FakeAddressInfoElectrum::DisconnectAfterTip) {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }

        let utxo_result = match scenario {
            FakeAddressInfoElectrum::MalformedUtxos => json!([
                {
                    "height": "not-a-number",
                    "tx_hash": "0000000000000000000000000000000000000000000000000000000000000000",
                    "tx_pos": 0,
                    "value": 1
                }
            ]),
            _ => json!([]),
        };
        if !write_electrum_method_response(
            &mut reader,
            &mut stream,
            "blockchain.scripthash.listunspent",
            utxo_result,
        ) {
            return;
        }

        let history_result = match scenario {
            FakeAddressInfoElectrum::MalformedHistory => json!([
                {
                    "height": 0,
                    "tx_hash": 42
                }
            ]),
            _ => json!([]),
        };
        let _ = write_electrum_method_response(
            &mut reader,
            &mut stream,
            "blockchain.scripthash.get_history",
            history_result,
        );
    }

    fn write_electrum_method_response(
        reader: &mut BufReader<TcpStream>,
        stream: &mut TcpStream,
        expected_method: &str,
        result: Value,
    ) -> bool {
        let Some((id, method)) = read_electrum_request(reader) else {
            return false;
        };
        if method != expected_method {
            let response = json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("unexpected method: {}", method),
                },
            });
            writeln!(stream, "{}", response).unwrap();
            stream.flush().unwrap();
            return false;
        }

        let response = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        });
        writeln!(stream, "{}", response).unwrap();
        stream.flush().unwrap();
        true
    }

    /// The next request that is not the `server.version` a client opens its connection with,
    /// which is answered here.
    fn read_electrum_request(reader: &mut BufReader<TcpStream>) -> Option<(Value, String)> {
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 {
                return None;
            }
            let request: Value = serde_json::from_str(&line).unwrap();
            let id = request.get("id").cloned().unwrap_or(Value::Null);
            let method = request
                .get("method")
                .and_then(Value::as_str)
                .expect("Electrum request missing method")
                .to_string();
            if method != "server.version" {
                return Some((id, method));
            }
            let answer = json!({ "jsonrpc": "2.0", "id": id, "result": ["fake", "1.4"] });
            writeln!(reader.get_mut(), "{answer}").unwrap();
        }
    }

    // --- Unit Tests: Helper Functions ---

    #[test]
    fn test_detect_account_type() {
        use crate::modules::onchain::detect_account_type;
        use crate::modules::onchain::AccountType;

        // Standard prefixes
        assert_eq!(
            detect_account_type("xpub6ABC").unwrap(),
            AccountType::Legacy
        );
        assert_eq!(
            detect_account_type("tpub6ABC").unwrap(),
            AccountType::Legacy
        );
        assert_eq!(
            detect_account_type("ypub6ABC").unwrap(),
            AccountType::WrappedSegwit
        );
        assert_eq!(
            detect_account_type("upub6ABC").unwrap(),
            AccountType::WrappedSegwit
        );
        assert_eq!(
            detect_account_type("zpub6ABC").unwrap(),
            AccountType::NativeSegwit
        );
        assert_eq!(
            detect_account_type("vpub6ABC").unwrap(),
            AccountType::NativeSegwit
        );

        // Actual test keys
        assert_eq!(detect_account_type(TEST_TPUB).unwrap(), AccountType::Legacy);
        assert_eq!(
            detect_account_type(TEST_UPUB).unwrap(),
            AccountType::WrappedSegwit
        );
        assert_eq!(
            detect_account_type(TEST_VPUB).unwrap(),
            AccountType::NativeSegwit
        );

        // Error cases
        assert!(detect_account_type("invalid_key").is_err());
        assert!(detect_account_type("ab").is_err()); // too short
    }

    #[test]
    fn test_detect_network_from_key() {
        use crate::modules::onchain::detect_network_from_key;
        use bitcoin::Network as BdkNetwork;

        // Mainnet prefixes
        assert_eq!(
            detect_network_from_key("xpub6ABC").unwrap(),
            BdkNetwork::Bitcoin
        );
        assert_eq!(
            detect_network_from_key("ypub6ABC").unwrap(),
            BdkNetwork::Bitcoin
        );
        assert_eq!(
            detect_network_from_key("zpub6ABC").unwrap(),
            BdkNetwork::Bitcoin
        );

        // Testnet prefixes
        assert_eq!(
            detect_network_from_key("tpub6ABC").unwrap(),
            BdkNetwork::Testnet
        );
        assert_eq!(
            detect_network_from_key("upub6ABC").unwrap(),
            BdkNetwork::Testnet
        );
        assert_eq!(
            detect_network_from_key("vpub6ABC").unwrap(),
            BdkNetwork::Testnet
        );

        // Actual test keys
        assert_eq!(
            detect_network_from_key(TEST_TPUB).unwrap(),
            BdkNetwork::Testnet
        );
        assert_eq!(
            detect_network_from_key(TEST_UPUB).unwrap(),
            BdkNetwork::Testnet
        );
        assert_eq!(
            detect_network_from_key(TEST_VPUB).unwrap(),
            BdkNetwork::Testnet
        );

        // Error cases
        assert!(detect_network_from_key("invalid").is_err());
        assert!(detect_network_from_key("ab").is_err());
    }

    #[test]
    fn normalized_trezor_keys_preserve_wallet_descriptors_and_addresses() {
        use super::super::implementation::{create_wallet, resolve_wallet_setup};
        use crate::modules::onchain::Network as OnchainNetwork;
        use bitcoin::bip32::{DerivationPath, Xpriv};
        use bitcoin::secp256k1::Secp256k1;

        let secp = Secp256k1::new();
        for (network, wallet_network, coin_type) in [
            (Network::Bitcoin, OnchainNetwork::Bitcoin, 0),
            (Network::Testnet, OnchainNetwork::Testnet, 1),
            (Network::Regtest, OnchainNetwork::Regtest, 1),
        ] {
            let master = Xpriv::new_master(network, &[7; 32]).unwrap();
            for (purpose, account_type, mainnet_version, testnet_version) in [
                (44, AccountType::Legacy, 0x0488b21e_u32, 0x043587cf_u32),
                (49, AccountType::WrappedSegwit, 0x049d7cb2, 0x044a5262),
                (84, AccountType::NativeSegwit, 0x04b24746, 0x045f1cf6),
                (86, AccountType::Taproot, 0x0488b21e, 0x043587cf),
            ] {
                let path = format!("m/{}'/{}'/2'", purpose, coin_type);
                let account = master
                    .derive_priv(&secp, &DerivationPath::from_str(&path).unwrap())
                    .unwrap();
                let normalized_key = Xpub::from_priv(&secp, &account).to_string();
                let mut payload = bitcoin::base58::decode_check(&normalized_key).unwrap();
                let version = if coin_type == 0 {
                    mainnet_version
                } else {
                    testnet_version
                };
                payload[..4].copy_from_slice(&version.to_be_bytes());
                let stored_key = bitcoin::base58::encode_check(&payload);
                let stored_override = (purpose == 86).then_some(AccountType::Taproot);
                let stored = resolve_wallet_setup(
                    &stored_key,
                    Some(wallet_network),
                    stored_override,
                    Some("73c5da0a"),
                )
                .unwrap();
                let normalized = resolve_wallet_setup(
                    &normalized_key,
                    Some(wallet_network),
                    Some(account_type),
                    Some("73c5da0a"),
                )
                .unwrap();
                assert_eq!(stored.external_desc, normalized.external_desc);
                assert_eq!(stored.internal_desc, normalized.internal_desc);
                assert_eq!(normalized.base_path, path);
                assert_eq!(normalized.account_type, account_type);
                let stored_wallet = create_wallet(&stored).unwrap();
                let normalized_wallet = create_wallet(&normalized).unwrap();
                for index in [0, 1] {
                    assert_eq!(
                        stored_wallet
                            .get_address(BdkAddressIndex::Peek(index))
                            .unwrap()
                            .address,
                        normalized_wallet
                            .get_address(BdkAddressIndex::Peek(index))
                            .unwrap()
                            .address
                    );
                    assert_eq!(
                        stored_wallet
                            .get_internal_address(BdkAddressIndex::Peek(index))
                            .unwrap()
                            .address,
                        normalized_wallet
                            .get_internal_address(BdkAddressIndex::Peek(index))
                            .unwrap()
                            .address
                    );
                }
                let child = account
                    .derive_priv(&secp, &DerivationPath::from_str("m/0/0").unwrap())
                    .unwrap();
                let public_key = bitcoin::CompressedPublicKey::from_private_key(
                    &secp,
                    &bitcoin::PrivateKey::new(child.private_key, network),
                )
                .unwrap();
                let expected = match account_type {
                    AccountType::Legacy => bitcoin::Address::p2pkh(public_key, network),
                    AccountType::WrappedSegwit => bitcoin::Address::p2shwpkh(&public_key, network),
                    AccountType::NativeSegwit => bitcoin::Address::p2wpkh(&public_key, network),
                    AccountType::Taproot => bitcoin::Address::p2tr(
                        &secp,
                        public_key.0.x_only_public_key().0,
                        None,
                        network,
                    ),
                };
                assert_eq!(
                    normalized_wallet
                        .get_address(BdkAddressIndex::Peek(0))
                        .unwrap()
                        .address
                        .to_string(),
                    expected.to_string()
                );
            }
        }
    }

    #[test]
    fn test_normalize_extended_key() {
        use crate::modules::onchain::normalize_extended_key;

        // tpub should remain unchanged
        let normalized_tpub = normalize_extended_key(TEST_TPUB).unwrap();
        assert!(
            normalized_tpub.starts_with("tpub"),
            "tpub should remain as tpub"
        );
        assert_eq!(normalized_tpub, TEST_TPUB);

        // upub should be converted to tpub
        let normalized_upub = normalize_extended_key(TEST_UPUB).unwrap();
        assert!(
            normalized_upub.starts_with("tpub"),
            "upub should be converted to tpub, got: {}",
            &normalized_upub[..4]
        );

        // vpub should be converted to tpub
        let normalized_vpub = normalize_extended_key(TEST_VPUB).unwrap();
        assert!(
            normalized_vpub.starts_with("tpub"),
            "vpub should be converted to tpub, got: {}",
            &normalized_vpub[..4]
        );

        // Error cases
        assert!(normalize_extended_key("ab").is_err());
        assert!(normalize_extended_key("invalidkey").is_err());
    }

    #[test]
    fn test_build_descriptors() {
        use crate::modules::onchain::build_descriptors;
        use crate::modules::onchain::AccountType;

        let test_key = "tpub_test_key";

        let (ext, int) = build_descriptors(test_key, AccountType::Legacy, None);
        assert_eq!(ext, "pkh(tpub_test_key/0/*)");
        assert_eq!(int, "pkh(tpub_test_key/1/*)");

        let (ext, int) = build_descriptors(test_key, AccountType::WrappedSegwit, None);
        assert_eq!(ext, "sh(wpkh(tpub_test_key/0/*))");
        assert_eq!(int, "sh(wpkh(tpub_test_key/1/*))");

        let (ext, int) = build_descriptors(test_key, AccountType::NativeSegwit, None);
        assert_eq!(ext, "wpkh(tpub_test_key/0/*)");
        assert_eq!(int, "wpkh(tpub_test_key/1/*)");

        let (ext, int) = build_descriptors(test_key, AccountType::Taproot, None);
        assert_eq!(ext, "tr(tpub_test_key/0/*)");
        assert_eq!(int, "tr(tpub_test_key/1/*)");

        // With key origin info
        let origin = Some(("73c5da0a", "84'/0'/0'"));
        let (ext, int) = build_descriptors(test_key, AccountType::NativeSegwit, origin);
        assert_eq!(ext, "wpkh([73c5da0a/84'/0'/0']tpub_test_key/0/*)");
        assert_eq!(int, "wpkh([73c5da0a/84'/0'/0']tpub_test_key/1/*)");
    }

    #[test]
    fn test_derive_base_path() {
        use crate::modules::onchain::derive_base_path;
        use crate::modules::onchain::AccountType;
        use bitcoin::Network as BdkNetwork;

        assert_eq!(
            derive_base_path(AccountType::Legacy, BdkNetwork::Bitcoin, 0),
            "m/44'/0'/0'"
        );
        assert_eq!(
            derive_base_path(AccountType::WrappedSegwit, BdkNetwork::Bitcoin, 0),
            "m/49'/0'/0'"
        );
        assert_eq!(
            derive_base_path(AccountType::NativeSegwit, BdkNetwork::Bitcoin, 0),
            "m/84'/0'/0'"
        );
        assert_eq!(
            derive_base_path(AccountType::Taproot, BdkNetwork::Bitcoin, 0),
            "m/86'/0'/0'"
        );

        // Testnet uses coin_type 1
        assert_eq!(
            derive_base_path(AccountType::Legacy, BdkNetwork::Testnet, 0),
            "m/44'/1'/0'"
        );
        assert_eq!(
            derive_base_path(AccountType::NativeSegwit, BdkNetwork::Testnet, 0),
            "m/84'/1'/0'"
        );

        // Non-zero account index
        assert_eq!(
            derive_base_path(AccountType::WrappedSegwit, BdkNetwork::Bitcoin, 2),
            "m/49'/0'/2'"
        );
        assert_eq!(
            derive_base_path(AccountType::NativeSegwit, BdkNetwork::Testnet, 5),
            "m/84'/1'/5'"
        );
    }

    #[test]
    fn test_fingerprint_validation() {
        use crate::modules::onchain::implementation::resolve_wallet_setup;

        // Valid 8-char hex fingerprint
        let result = resolve_wallet_setup(TEST_VPUB, None, None, Some("73c5da0a"));
        assert!(result.is_ok(), "Valid fingerprint should be accepted");

        // Too short
        let result = resolve_wallet_setup(TEST_VPUB, None, None, Some("73c5"));
        assert!(result.is_err(), "Short fingerprint should be rejected");

        // Too long
        let result = resolve_wallet_setup(TEST_VPUB, None, None, Some("73c5da0aff"));
        assert!(result.is_err(), "Long fingerprint should be rejected");

        // Non-hex characters
        let result = resolve_wallet_setup(TEST_VPUB, None, None, Some("73c5zz0a"));
        assert!(result.is_err(), "Non-hex fingerprint should be rejected");

        // Empty string
        let result = resolve_wallet_setup(TEST_VPUB, None, None, Some(""));
        assert!(result.is_err(), "Empty fingerprint should be rejected");

        // None fingerprint (valid — key origin omitted from descriptor)
        let result = resolve_wallet_setup(TEST_VPUB, None, None, None);
        assert!(result.is_ok(), "None fingerprint should be accepted");

        // Uppercase hex is accepted and normalized to lowercase in descriptor
        let result = resolve_wallet_setup(TEST_VPUB, None, None, Some("73C5DA0A"));
        assert!(
            result.is_ok(),
            "Uppercase hex fingerprint should be accepted"
        );
        let setup = result.unwrap();
        assert!(
            setup.external_desc.contains("73c5da0a"),
            "Fingerprint should be lowercased in descriptor, got: {}",
            setup.external_desc
        );
    }

    #[test]
    fn test_validate_outputs() {
        use crate::modules::onchain::compose::validate_outputs;
        use crate::modules::onchain::ComposeOutput;
        use bitcoin::Network as BdkNetwork;

        let net = BdkNetwork::Testnet;
        let valid_addr = TEST_TESTNET_BECH32_ADDR;

        // Empty outputs
        let r = validate_outputs(&[], net);
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("At least one output"));

        // OP_RETURN only (no recipient)
        let r = validate_outputs(
            &[ComposeOutput::OpReturn {
                data_hex: "cafe".into(),
            }],
            net,
        );
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("Payment or SendMax"));

        // Zero-amount payment
        let r = validate_outputs(
            &[ComposeOutput::Payment {
                address: valid_addr.into(),
                amount_sats: 0,
            }],
            net,
        );
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("greater than zero"));

        // Multiple SendMax
        let r = validate_outputs(
            &[
                ComposeOutput::SendMax {
                    address: valid_addr.into(),
                },
                ComposeOutput::SendMax {
                    address: valid_addr.into(),
                },
            ],
            net,
        );
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("Only one SendMax"));

        // Empty OP_RETURN data
        let r = validate_outputs(
            &[
                ComposeOutput::Payment {
                    address: valid_addr.into(),
                    amount_sats: 1_000,
                },
                ComposeOutput::OpReturn {
                    data_hex: "".into(),
                },
            ],
            net,
        );
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("must not be empty"));

        // OP_RETURN > 80 bytes (81 bytes = 162 hex chars)
        let r = validate_outputs(
            &[
                ComposeOutput::Payment {
                    address: valid_addr.into(),
                    amount_sats: 1_000,
                },
                ComposeOutput::OpReturn {
                    data_hex: "aa".repeat(81),
                },
            ],
            net,
        );
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("80-byte"));

        // Invalid address for network (regtest addr on testnet)
        let r = validate_outputs(
            &[ComposeOutput::Payment {
                address: TEST_REGTEST_BECH32_ADDR.into(),
                amount_sats: 1_000,
            }],
            net,
        );
        assert!(r.is_err());
        let err = r.unwrap_err();
        assert!(err.contains("network mismatch") || err.contains("Address"));

        // Valid outputs pass
        let r = validate_outputs(
            &[
                ComposeOutput::Payment {
                    address: valid_addr.into(),
                    amount_sats: 5_000,
                },
                ComposeOutput::OpReturn {
                    data_hex: "deadbeef".into(),
                },
            ],
            net,
        );
        assert!(r.is_ok());

        // Valid SendMax + Payment + OpReturn
        let r = validate_outputs(
            &[
                ComposeOutput::Payment {
                    address: valid_addr.into(),
                    amount_sats: 1_000,
                },
                ComposeOutput::SendMax {
                    address: valid_addr.into(),
                },
                ComposeOutput::OpReturn {
                    data_hex: "cafe".into(),
                },
            ],
            net,
        );
        assert!(r.is_ok());
    }

    #[tokio::test]
    async fn test_compose_empty_fee_rates() {
        use crate::modules::onchain::{ComposeOutput, ComposeParams};

        let params = ComposeParams {
            wallet: test_wallet_params(None),
            outputs: vec![ComposeOutput::Payment {
                address: TEST_TESTNET_BECH32_ADDR.to_string(),
                amount_sats: 5_000,
            }],
            fee_rates: vec![],
            coin_selection: None,
        };

        let results = crate::modules::onchain::compose_transaction(params).await;
        assert!(
            results.is_empty(),
            "Empty fee_rates should return empty vec"
        );
    }

    // --- Integration Tests: get_account_info ---

    #[tokio::test]
    #[ignore]
    async fn test_get_account_info_tpub() {
        use crate::modules::onchain::get_account_info;
        use crate::modules::onchain::AccountType;

        let result = get_account_info(TEST_TPUB, ACCOUNT_INFO_ELECTRUM_URL, None, None, None).await;

        let info = result.expect("get_account_info(tpub) should succeed");
        assert_eq!(info.account_type, AccountType::Legacy);
        let balance: u64 = info.balance;
        assert!(
            balance >= 100_000,
            "Expected balance >= 100,000 sats, got {}",
            balance
        );
        assert!(
            info.utxo_count >= 1,
            "Expected at least 1 UTXO, got {}",
            info.utxo_count
        );
        assert!(info.block_height > 0, "Expected block_height > 0");
        assert!(
            info.account.path.starts_with("m/44'/1'/"),
            "Expected BIP44 testnet path, got {}",
            info.account.path
        );
        assert!(!info.account.utxo.is_empty(), "Expected non-empty UTXOs");

        // Verify address structure
        assert!(
            !info.account.addresses.unused.is_empty(),
            "Expected unused addresses"
        );
        for addr in &info.account.addresses.used {
            assert!(!addr.address.is_empty());
            assert!(addr.path.starts_with("m/44'/1'/"));
            assert!(addr.transfers > 0);
        }

        for utxo in &info.account.utxo {
            assert!(!utxo.txid.is_empty(), "UTXO should have non-empty txid");
            let amount: u64 = utxo.amount;
            assert!(amount > 0, "UTXO amount should be > 0");
            assert!(!utxo.path.is_empty(), "UTXO should have a derivation path");
        }

        println!(
            "tpub account info: balance={}, utxos={}, path={}, block_height={}",
            info.balance, info.utxo_count, info.account.path, info.block_height
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_account_info_upub() {
        use crate::modules::onchain::get_account_info;
        use crate::modules::onchain::AccountType;

        let result = get_account_info(TEST_UPUB, ACCOUNT_INFO_ELECTRUM_URL, None, None, None).await;

        let info = result.expect("get_account_info(upub) should succeed");
        assert_eq!(info.account_type, AccountType::WrappedSegwit);
        let balance: u64 = info.balance;
        assert!(
            balance >= 100_000,
            "Expected balance >= 100,000 sats, got {}",
            balance
        );
        assert!(
            info.utxo_count >= 1,
            "Expected at least 1 UTXO, got {}",
            info.utxo_count
        );
        assert!(info.block_height > 0);
        assert!(
            info.account.path.starts_with("m/49'/1'/"),
            "Expected BIP49 testnet path, got {}",
            info.account.path
        );
        assert!(!info.account.utxo.is_empty());

        for utxo in &info.account.utxo {
            assert!(!utxo.txid.is_empty());
            let amount: u64 = utxo.amount;
            assert!(amount > 0);
        }

        println!(
            "upub account info: balance={}, utxos={}, path={}, block_height={}",
            info.balance, info.utxo_count, info.account.path, info.block_height
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_account_info_vpub() {
        use crate::modules::onchain::get_account_info;
        use crate::modules::onchain::AccountType;

        let result = get_account_info(TEST_VPUB, ACCOUNT_INFO_ELECTRUM_URL, None, None, None).await;

        let info = result.expect("get_account_info(vpub) should succeed");
        assert_eq!(info.account_type, AccountType::NativeSegwit);
        let balance: u64 = info.balance;
        assert!(
            balance >= 100_000,
            "Expected balance >= 100,000 sats, got {}",
            balance
        );
        assert!(
            info.utxo_count >= 1,
            "Expected at least 1 UTXO, got {}",
            info.utxo_count
        );
        assert!(info.block_height > 0);
        assert!(
            info.account.path.starts_with("m/84'/1'/"),
            "Expected BIP84 testnet path, got {}",
            info.account.path
        );
        assert!(!info.account.utxo.is_empty());

        for utxo in &info.account.utxo {
            assert!(!utxo.txid.is_empty());
            let amount: u64 = utxo.amount;
            assert!(amount > 0);
        }

        println!(
            "vpub account info: balance={}, utxos={}, path={}, block_height={}",
            info.balance, info.utxo_count, info.account.path, info.block_height
        );
    }

    // --- Integration Tests: get_address_info ---

    #[tokio::test]
    #[ignore]
    async fn test_get_address_info_legacy() {
        use crate::modules::onchain::get_address_info;

        let result = get_address_info(TEST_LEGACY_ADDR, ACCOUNT_INFO_ELECTRUM_URL, None).await;

        let info = result.expect("get_address_info(legacy) should succeed");
        assert_eq!(info.address, TEST_LEGACY_ADDR);
        let balance: u64 = info.balance;
        assert!(
            balance >= 100_000,
            "Expected balance >= 100,000 sats, got {}",
            balance
        );
        assert!(!info.utxos.is_empty(), "Expected non-empty UTXOs");
        assert!(
            info.transfers >= 1,
            "Expected at least 1 transfer, got {}",
            info.transfers
        );
        assert!(info.block_height > 0);

        for utxo in &info.utxos {
            assert_eq!(utxo.address, TEST_LEGACY_ADDR);
            assert!(!utxo.txid.is_empty());
            let amount: u64 = utxo.amount;
            assert!(amount > 0);
        }

        println!(
            "Legacy address info: balance={}, utxos={}, transfers={}, block_height={}",
            info.balance,
            info.utxos.len(),
            info.transfers,
            info.block_height
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_address_info_p2sh() {
        use crate::modules::onchain::get_address_info;

        let result = get_address_info(TEST_P2SH_ADDR, ACCOUNT_INFO_ELECTRUM_URL, None).await;

        let info = result.expect("get_address_info(p2sh) should succeed");
        assert_eq!(info.address, TEST_P2SH_ADDR);
        let balance: u64 = info.balance;
        assert!(
            balance >= 100_000,
            "Expected balance >= 100,000 sats, got {}",
            balance
        );
        assert!(!info.utxos.is_empty());
        assert!(info.transfers >= 1);
        assert!(info.block_height > 0);

        for utxo in &info.utxos {
            assert_eq!(utxo.address, TEST_P2SH_ADDR);
        }

        println!(
            "P2SH address info: balance={}, utxos={}, transfers={}, block_height={}",
            info.balance,
            info.utxos.len(),
            info.transfers,
            info.block_height
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_address_info_regtest_bech32() {
        use crate::modules::onchain::get_address_info;

        let result =
            get_address_info(TEST_REGTEST_BECH32_ADDR, ACCOUNT_INFO_ELECTRUM_URL, None).await;

        let info = result.expect("get_address_info(regtest bech32) should succeed");
        assert_eq!(info.address, TEST_REGTEST_BECH32_ADDR);
        let balance: u64 = info.balance;
        assert!(
            balance >= 100_000,
            "Expected balance >= 100,000 sats, got {}",
            balance
        );
        assert!(!info.utxos.is_empty());
        assert!(info.transfers >= 1);
        assert!(info.block_height > 0);

        for utxo in &info.utxos {
            assert_eq!(utxo.address, TEST_REGTEST_BECH32_ADDR);
        }

        println!(
            "Regtest bech32 address info: balance={}, utxos={}, transfers={}, block_height={}",
            info.balance,
            info.utxos.len(),
            info.transfers,
            info.block_height
        );
    }

    // --- Error / Edge Case Tests ---

    #[test]
    fn test_get_account_info_invalid_key() {
        use crate::modules::onchain::get_account_info;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(get_account_info(
            "not_a_valid_xpub",
            ACCOUNT_INFO_ELECTRUM_URL,
            None,
            None,
            None,
        ));

        assert!(result.is_err(), "Expected error for invalid key");
    }

    #[test]
    fn test_get_account_info_network_mismatch() {
        use crate::modules::onchain::get_account_info;
        use crate::modules::onchain::{AccountInfoError, Network as OnchainNetwork};

        let rt = tokio::runtime::Runtime::new().unwrap();
        // tpub is testnet, but we specify Bitcoin (mainnet) — should get NetworkMismatch
        let result = rt.block_on(get_account_info(
            TEST_TPUB,
            ACCOUNT_INFO_ELECTRUM_URL,
            Some(OnchainNetwork::Bitcoin),
            None,
            None,
        ));

        assert!(result.is_err(), "Expected NetworkMismatch error");
        match result.unwrap_err() {
            AccountInfoError::NetworkMismatch { .. } => {}
            other => panic!("Expected NetworkMismatch, got: {:?}", other),
        }
    }

    #[test]
    fn test_get_address_info_invalid_address() {
        use crate::modules::onchain::get_address_info;
        use crate::modules::onchain::AccountInfoError;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(get_address_info(
            "not_a_valid_address",
            ACCOUNT_INFO_ELECTRUM_URL,
            None,
        ));

        assert!(result.is_err(), "Expected error for invalid address");
        match result.unwrap_err() {
            AccountInfoError::InvalidAddress { .. } => {}
            other => panic!("Expected InvalidAddress, got: {:?}", other),
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_address_info_invalid_electrum() {
        use crate::modules::onchain::get_address_info;

        let result = get_address_info(TEST_LEGACY_ADDR, "invalid://url", None).await;

        assert!(result.is_err(), "Expected error for invalid electrum URL");
    }

    #[tokio::test]
    async fn test_get_address_info_empty_history_and_utxos() {
        use crate::modules::onchain::get_address_info;
        use crate::modules::onchain::Network as OnchainNetwork;

        let electrum_url = start_fake_address_info_electrum(FakeAddressInfoElectrum::Empty);
        let result = get_address_info(
            TEST_TESTNET_BECH32_ADDR,
            &electrum_url,
            Some(OnchainNetwork::Testnet),
        )
        .await
        .expect("empty Electrum history and UTXOs should succeed");

        assert_eq!(result.address, TEST_TESTNET_BECH32_ADDR);
        assert_eq!(result.balance, 0);
        assert!(result.utxos.is_empty());
        assert_eq!(result.transfers, 0);
        assert_eq!(result.block_height, 100);
    }

    #[tokio::test]
    async fn test_get_address_info_malformed_utxo_response_returns_error() {
        use crate::modules::onchain::get_address_info;
        use crate::modules::onchain::{AccountInfoError, Network as OnchainNetwork};

        let electrum_url =
            start_fake_address_info_electrum(FakeAddressInfoElectrum::MalformedUtxos);
        let result = get_address_info(
            TEST_TESTNET_BECH32_ADDR,
            &electrum_url,
            Some(OnchainNetwork::Testnet),
        )
        .await;

        match result.unwrap_err() {
            AccountInfoError::ElectrumError { error_details } => {
                assert!(error_details.contains("Failed to list UTXOs"));
            }
            other => panic!("Expected ElectrumError, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_get_address_info_malformed_history_response_returns_error() {
        use crate::modules::onchain::get_address_info;
        use crate::modules::onchain::{AccountInfoError, Network as OnchainNetwork};

        let electrum_url =
            start_fake_address_info_electrum(FakeAddressInfoElectrum::MalformedHistory);
        let result = get_address_info(
            TEST_TESTNET_BECH32_ADDR,
            &electrum_url,
            Some(OnchainNetwork::Testnet),
        )
        .await;

        match result.unwrap_err() {
            AccountInfoError::ElectrumError { error_details } => {
                assert!(error_details.contains("Failed to get history"));
            }
            other => panic!("Expected ElectrumError, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_get_address_info_network_disconnect_returns_error() {
        use crate::modules::onchain::get_address_info;
        use crate::modules::onchain::{AccountInfoError, Network as OnchainNetwork};

        let electrum_url =
            start_fake_address_info_electrum(FakeAddressInfoElectrum::DisconnectAfterTip);
        let result = get_address_info(
            TEST_TESTNET_BECH32_ADDR,
            &electrum_url,
            Some(OnchainNetwork::Testnet),
        )
        .await;

        match result.unwrap_err() {
            AccountInfoError::ElectrumError { error_details } => {
                assert!(error_details.contains("Failed to list UTXOs"));
            }
            other => panic!("Expected ElectrumError, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_get_address_info_network_mismatch() {
        use crate::modules::onchain::get_address_info;
        use crate::modules::onchain::{AccountInfoError, Network as OnchainNetwork};

        let result = get_address_info(
            TEST_TESTNET_BECH32_ADDR,
            ACCOUNT_INFO_ELECTRUM_URL,
            Some(OnchainNetwork::Bitcoin),
        )
        .await;

        match result.unwrap_err() {
            AccountInfoError::NetworkMismatch { .. } => {}
            other => panic!("Expected NetworkMismatch, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_account_info_blocking_task_panic_returns_error() {
        use crate::modules::onchain::AccountInfoError;

        let result =
            run_account_info_blocking("test address info", || -> Result<(), AccountInfoError> {
                panic!("simulated address info panic")
            })
            .await;

        match result.unwrap_err() {
            AccountInfoError::SyncError { error_details } => {
                assert_eq!(
                    error_details,
                    "test address info task panicked: simulated address info panic"
                );
            }
            other => panic!("Expected SyncError, got: {:?}", other),
        }
    }

    // ========================================================================
    // Transaction History Tests
    // ========================================================================

    #[test]
    fn test_get_transaction_history_invalid_key() {
        use crate::modules::onchain::get_transaction_history;
        use crate::modules::onchain::AccountInfoError;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(get_transaction_history(
            "not_a_valid_xpub",
            ACCOUNT_INFO_ELECTRUM_URL,
            None,
            None,
        ));

        assert!(result.is_err(), "Expected error for invalid key");
        match result.unwrap_err() {
            AccountInfoError::InvalidExtendedKey { .. }
            | AccountInfoError::UnsupportedKeyType { .. } => {}
            other => panic!(
                "Expected InvalidExtendedKey or UnsupportedKeyType, got: {:?}",
                other
            ),
        }
    }

    #[test]
    fn test_get_transaction_history_network_mismatch() {
        use crate::modules::onchain::get_transaction_history;
        use crate::modules::onchain::{AccountInfoError, Network as OnchainNetwork};

        let rt = tokio::runtime::Runtime::new().unwrap();
        // tpub is testnet, but we specify Bitcoin (mainnet) — should get NetworkMismatch
        let result = rt.block_on(get_transaction_history(
            TEST_TPUB,
            ACCOUNT_INFO_ELECTRUM_URL,
            Some(OnchainNetwork::Bitcoin),
            None,
        ));

        assert!(result.is_err(), "Expected NetworkMismatch error");
        match result.unwrap_err() {
            AccountInfoError::NetworkMismatch { .. } => {}
            other => panic!("Expected NetworkMismatch, got: {:?}", other),
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_transaction_history_vpub() {
        use crate::modules::onchain::get_transaction_history;
        use crate::modules::onchain::{AccountType, TxDirection};

        let result =
            get_transaction_history(TEST_VPUB, ACCOUNT_INFO_ELECTRUM_URL, None, None).await;

        let info = result.expect("get_transaction_history(vpub) should succeed");
        assert_eq!(info.account_type, AccountType::NativeSegwit);
        assert!(info.block_height > 0, "Expected block_height > 0");
        assert!(info.tx_count > 0, "Expected at least 1 transaction");
        assert_eq!(info.tx_count, info.transactions.len() as u32);

        // Balance should be consistent
        assert!(info.balance.total >= info.balance.confirmed);
        assert_eq!(
            info.balance.spendable,
            info.balance.confirmed + info.balance.trusted_pending
        );

        // Verify transaction fields
        for tx in &info.transactions {
            assert!(
                !tx.txid.is_empty(),
                "Transaction should have non-empty txid"
            );
            assert!(
                tx.received > 0 || tx.sent > 0,
                "Transaction should have some value"
            );

            match tx.direction {
                TxDirection::Sent => assert!(tx.sent > 0),
                TxDirection::Received => assert!(tx.received > 0),
                TxDirection::SelfTransfer => {
                    assert!(tx.sent > 0);
                    assert!(tx.received > 0);
                }
            }
        }

        // Verify sort order: unconfirmed first, then by timestamp descending
        let mut prev_timestamp: Option<u64> = None;
        let mut seen_confirmed = false;
        for tx in &info.transactions {
            if tx.timestamp.is_none() {
                assert!(
                    !seen_confirmed,
                    "Unconfirmed txs should come before confirmed"
                );
            } else {
                seen_confirmed = true;
                if let Some(prev) = prev_timestamp {
                    assert!(
                        tx.timestamp.unwrap() <= prev,
                        "Confirmed txs should be sorted newest first"
                    );
                }
                prev_timestamp = tx.timestamp;
            }
        }

        println!(
            "vpub tx history: tx_count={}, balance={}, block_height={}",
            info.tx_count, info.balance.confirmed, info.block_height
        );
    }

    // ========================================================================
    // Transaction Detail Tests
    // ========================================================================

    #[test]
    fn test_get_transaction_detail_invalid_key() {
        use crate::modules::onchain::get_transaction_detail;
        use crate::modules::onchain::AccountInfoError;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(get_transaction_detail(
            "not_a_valid_xpub",
            ACCOUNT_INFO_ELECTRUM_URL,
            "0000000000000000000000000000000000000000000000000000000000000000",
            None,
            None,
        ));

        assert!(result.is_err(), "Expected error for invalid key");
        match result.unwrap_err() {
            AccountInfoError::InvalidExtendedKey { .. }
            | AccountInfoError::UnsupportedKeyType { .. } => {}
            other => panic!(
                "Expected InvalidExtendedKey or UnsupportedKeyType, got: {:?}",
                other
            ),
        }
    }

    #[test]
    fn test_get_transaction_detail_invalid_txid() {
        use crate::modules::onchain::get_transaction_detail;
        use crate::modules::onchain::AccountInfoError;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(get_transaction_detail(
            TEST_VPUB,
            ACCOUNT_INFO_ELECTRUM_URL,
            "not_a_valid_txid",
            None,
            None,
        ));

        assert!(result.is_err(), "Expected error for invalid txid");
        match result.unwrap_err() {
            AccountInfoError::InvalidTxid { .. } => {}
            other => panic!("Expected InvalidTxid, got: {:?}", other),
        }
    }

    #[test]
    fn test_get_transaction_detail_network_mismatch() {
        use crate::modules::onchain::get_transaction_detail;
        use crate::modules::onchain::{AccountInfoError, Network as OnchainNetwork};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(get_transaction_detail(
            TEST_TPUB,
            ACCOUNT_INFO_ELECTRUM_URL,
            "0000000000000000000000000000000000000000000000000000000000000000",
            Some(OnchainNetwork::Bitcoin),
            None,
        ));

        assert!(result.is_err(), "Expected NetworkMismatch error");
        match result.unwrap_err() {
            AccountInfoError::NetworkMismatch { .. } => {}
            other => panic!("Expected NetworkMismatch, got: {:?}", other),
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_transaction_detail_not_found() {
        use crate::modules::onchain::get_transaction_detail;
        use crate::modules::onchain::AccountInfoError;

        // Valid txid format but not present in the wallet
        let result = get_transaction_detail(
            TEST_VPUB,
            ACCOUNT_INFO_ELECTRUM_URL,
            "0000000000000000000000000000000000000000000000000000000000000001",
            None,
            None,
        )
        .await;

        assert!(result.is_err(), "Expected error for txid not in wallet");
        match result.unwrap_err() {
            AccountInfoError::TransactionNotFound { .. } => {}
            other => panic!("Expected TransactionNotFound, got: {:?}", other),
        }
    }

    // ========================================================================
    // classify_tx unit tests
    // ========================================================================

    #[test]
    fn test_classify_tx_received() {
        use crate::modules::onchain::types::classify_tx;
        use crate::modules::onchain::TxDirection;

        let (dir, amount, net) = classify_tx(0, 50_000, None);
        assert_eq!(dir, TxDirection::Received);
        assert_eq!(amount, 50_000);
        assert_eq!(net, 50_000);
    }

    #[test]
    fn test_classify_tx_sent() {
        use crate::modules::onchain::types::classify_tx;
        use crate::modules::onchain::TxDirection;

        let (dir, amount, net) = classify_tx(100_000, 40_000, Some(1_000));
        assert_eq!(dir, TxDirection::Sent);
        assert_eq!(amount, 59_000); // 100k - 40k - 1k
        assert_eq!(net, -60_000);
    }

    #[test]
    fn test_classify_tx_self_transfer() {
        use crate::modules::onchain::types::classify_tx;
        use crate::modules::onchain::TxDirection;

        let (dir, amount, net) = classify_tx(100_000, 99_500, Some(500));
        assert_eq!(dir, TxDirection::SelfTransfer);
        assert_eq!(amount, 500); // fee
        assert_eq!(net, -500);
    }

    #[test]
    fn test_classify_tx_sent_with_change_exceeding_fee() {
        use crate::modules::onchain::types::classify_tx;
        use crate::modules::onchain::TxDirection;

        // Both sent and received > 0, but net outflow exceeds fee => Sent
        let (dir, amount, net) = classify_tx(100_000, 30_000, Some(1_000));
        assert_eq!(dir, TxDirection::Sent);
        assert_eq!(amount, 69_000); // 100k - 30k - 1k
        assert_eq!(net, -70_000);
    }

    #[test]
    fn test_classify_tx_large_values_no_truncation() {
        use crate::modules::onchain::types::classify_tx;

        // Values near u64::MAX / 2 that would overflow i64 if cast directly
        let large = (i64::MAX as u64) + 1; // 2^63
        let (_, _, net) = classify_tx(large, 0, Some(1_000));
        // net should be negative and clamped (since -(2^63) fits exactly in i64::MIN)
        assert!(net < 0);
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_transaction_detail_vpub() {
        use crate::modules::onchain::{
            get_transaction_detail, get_transaction_history, TxDirection,
        };

        // First get a known txid from the history
        let history = get_transaction_history(TEST_VPUB, ACCOUNT_INFO_ELECTRUM_URL, None, None)
            .await
            .expect("get_transaction_history should succeed");

        assert!(
            !history.transactions.is_empty(),
            "Need at least 1 tx to test detail"
        );

        let target_tx = &history.transactions[0];
        let target_txid = &target_tx.txid;

        let detail = get_transaction_detail(
            TEST_VPUB,
            ACCOUNT_INFO_ELECTRUM_URL,
            target_txid,
            None,
            None,
        )
        .await
        .expect("get_transaction_detail should succeed");

        // Verify txid matches
        assert_eq!(detail.txid, *target_txid);

        // Verify summary fields match the history entry
        assert_eq!(detail.received, target_tx.received);
        assert_eq!(detail.sent, target_tx.sent);
        assert_eq!(detail.net, target_tx.net);
        assert_eq!(detail.amount, target_tx.amount);
        assert_eq!(detail.fee, target_tx.fee);
        assert_eq!(detail.direction, target_tx.direction);

        // Verify detail fields
        assert!(!detail.inputs.is_empty(), "Transaction should have inputs");
        assert!(
            !detail.outputs.is_empty(),
            "Transaction should have outputs"
        );
        assert!(detail.size > 0, "Transaction size should be > 0");
        assert!(detail.vsize > 0, "Transaction vsize should be > 0");
        assert!(detail.weight > 0, "Transaction weight should be > 0");
        assert!(detail.vsize <= detail.size, "vsize should be <= size");

        // Fee rate should be present when fee is known
        if detail.fee.is_some() {
            assert!(
                detail.fee_rate.is_some(),
                "fee_rate should be present when fee is known"
            );
            assert!(
                detail.fee_rate.unwrap() > 0.0,
                "fee_rate should be positive"
            );
        }

        // For received txs, at least one output should be ours
        if detail.direction == TxDirection::Received {
            assert!(
                detail.outputs.iter().any(|o| o.is_mine),
                "Received tx should have at least one is_mine output"
            );
        }

        // Verify input fields
        for inp in &detail.inputs {
            assert!(!inp.txid.is_empty(), "Input should have non-empty txid");
        }

        // Verify output fields
        for out in &detail.outputs {
            assert!(
                !out.script_pubkey.is_empty(),
                "Output should have script_pubkey"
            );
        }

        println!(
            "vpub tx detail: txid={}, inputs={}, outputs={}, size={}, vsize={}, fee_rate={:?}",
            detail.txid,
            detail.inputs.len(),
            detail.outputs.len(),
            detail.size,
            detail.vsize,
            detail.fee_rate
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_history_transaction_amount() {
        use crate::modules::onchain::{get_transaction_history, TxDirection};

        let history = get_transaction_history(TEST_VPUB, ACCOUNT_INFO_ELECTRUM_URL, None, None)
            .await
            .expect("get_transaction_history should succeed");

        assert!(!history.transactions.is_empty(), "Need at least 1 tx");

        for tx in &history.transactions {
            match tx.direction {
                TxDirection::Received => {
                    assert_eq!(
                        tx.amount, tx.received,
                        "Received amount should equal received (txid={})",
                        tx.txid
                    );
                }
                TxDirection::Sent => {
                    let expected = tx
                        .sent
                        .saturating_sub(tx.received)
                        .saturating_sub(tx.fee.unwrap_or(0));
                    assert_eq!(
                        tx.amount, expected,
                        "Sent amount should equal sent - received - fee (txid={})",
                        tx.txid
                    );
                }
                TxDirection::SelfTransfer => {
                    assert_eq!(
                        tx.amount,
                        tx.fee.unwrap_or(0),
                        "SelfTransfer amount should equal fee (txid={})",
                        tx.txid
                    );
                }
            }
        }

        println!(
            "Verified amount field for {} transactions",
            history.transactions.len()
        );
    }

    // ========================================================================
    // Compose Transaction Tests (BDK-based, signer-agnostic)
    // ========================================================================

    fn test_wallet_params(fingerprint: Option<String>) -> crate::modules::onchain::WalletParams {
        crate::modules::onchain::WalletParams {
            extended_key: TEST_VPUB.to_string(),
            electrum_url: ACCOUNT_INFO_ELECTRUM_URL.to_string(),
            fingerprint,
            network: None,
            account_type: None,
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_compose_basic_payment() {
        use crate::modules::onchain::{
            compose_transaction, ComposeOutput, ComposeParams, ComposeResult,
        };

        let params = ComposeParams {
            wallet: test_wallet_params(None),
            outputs: vec![ComposeOutput::Payment {
                address: TEST_TESTNET_BECH32_ADDR.to_string(),
                amount_sats: 5_000,
            }],
            fee_rates: vec![2.0],
            coin_selection: None,
        };

        let results = compose_transaction(params).await;
        assert_eq!(results.len(), 1);

        match &results[0] {
            ComposeResult::Success {
                psbt,
                fee,
                total_spent,
                ..
            } => {
                assert!(!psbt.is_empty(), "PSBT should not be empty");
                assert!(*fee > 0, "Fee should be > 0");
                assert!(
                    *total_spent > 5_000,
                    "total_spent should be > payment amount"
                );

                use base64::{engine::general_purpose, Engine as _};
                let decoded = general_purpose::STANDARD.decode(psbt);
                assert!(decoded.is_ok(), "PSBT should be valid base64");
            }
            ComposeResult::Error { error } => panic!("Compose failed: {}", error),
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_compose_send_max() {
        use crate::modules::onchain::{
            compose_transaction, ComposeOutput, ComposeParams, ComposeResult,
        };

        let params = ComposeParams {
            wallet: test_wallet_params(None),
            outputs: vec![ComposeOutput::SendMax {
                address: TEST_TESTNET_BECH32_ADDR.to_string(),
            }],
            fee_rates: vec![1.0],
            coin_selection: None,
        };

        let results = compose_transaction(params).await;
        assert_eq!(results.len(), 1);

        match &results[0] {
            ComposeResult::Success {
                fee, total_spent, ..
            } => {
                assert!(*fee > 0, "Fee should be > 0");
                assert!(*total_spent > 0, "Should have funds to send");
            }
            ComposeResult::Error { error } => panic!("SendMax compose failed: {}", error),
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_compose_send_max_with_payment() {
        use crate::modules::onchain::{
            compose_transaction, ComposeOutput, ComposeParams, ComposeResult,
        };

        let params = ComposeParams {
            wallet: test_wallet_params(None),
            outputs: vec![
                ComposeOutput::Payment {
                    address: TEST_TESTNET_BECH32_ADDR.to_string(),
                    amount_sats: 1_000,
                },
                ComposeOutput::SendMax {
                    address: TEST_TESTNET_BECH32_ADDR.to_string(),
                },
            ],
            fee_rates: vec![1.0],
            coin_selection: None,
        };

        let results = compose_transaction(params).await;
        assert_eq!(results.len(), 1);

        match &results[0] {
            ComposeResult::Success {
                fee, total_spent, ..
            } => {
                assert!(*fee > 0, "Fee should be > 0");
                assert!(
                    *total_spent >= 1_000 + fee,
                    "total_spent should cover payment + fee"
                );
            }
            ComposeResult::Error { error } => panic!("SendMax+Payment compose failed: {}", error),
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_compose_insufficient_funds() {
        use crate::modules::onchain::{
            compose_transaction, ComposeOutput, ComposeParams, ComposeResult,
        };

        let params = ComposeParams {
            wallet: test_wallet_params(None),
            outputs: vec![ComposeOutput::Payment {
                address: TEST_TESTNET_BECH32_ADDR.to_string(),
                amount_sats: 999_999_999_999,
            }],
            fee_rates: vec![2.0],
            coin_selection: None,
        };

        let results = compose_transaction(params).await;
        assert_eq!(results.len(), 1);
        assert!(matches!(&results[0], ComposeResult::Error { .. }));
    }

    #[tokio::test]
    #[ignore]
    async fn test_compose_multiple_fee_rates() {
        use crate::modules::onchain::{
            compose_transaction, ComposeOutput, ComposeParams, ComposeResult,
        };

        let params = ComposeParams {
            wallet: test_wallet_params(None),
            outputs: vec![ComposeOutput::Payment {
                address: TEST_TESTNET_BECH32_ADDR.to_string(),
                amount_sats: 5_000,
            }],
            fee_rates: vec![1.0, 5.0, 20.0],
            coin_selection: None,
        };

        let results = compose_transaction(params).await;
        assert_eq!(results.len(), 3);

        let mut prev_fee = 0u64;
        for (i, result) in results.iter().enumerate() {
            match result {
                ComposeResult::Success { fee, .. } => {
                    assert!(
                        *fee > prev_fee,
                        "Fee level {} ({} sats) should be > previous ({} sats)",
                        i,
                        fee,
                        prev_fee
                    );
                    prev_fee = *fee;
                }
                ComposeResult::Error { error } => panic!("Fee level {} failed: {}", i, error),
            }
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_compose_with_fingerprint() {
        use crate::modules::onchain::{
            compose_transaction, ComposeOutput, ComposeParams, ComposeResult,
        };

        let params = ComposeParams {
            wallet: test_wallet_params(Some("73c5da0a".to_string())),
            outputs: vec![ComposeOutput::Payment {
                address: TEST_TESTNET_BECH32_ADDR.to_string(),
                amount_sats: 5_000,
            }],
            fee_rates: vec![2.0],
            coin_selection: None,
        };

        let results = compose_transaction(params).await;
        assert_eq!(results.len(), 1);
        assert!(
            matches!(&results[0], ComposeResult::Success { .. }),
            "Compose with fingerprint should succeed"
        );
    }

    // ------------------------------------------------------------------
    // watch_only_activity_from_detail: persistence-ready activity building
    // ------------------------------------------------------------------

    mod watch_only_activity {
        use super::super::super::implementation::watch_only_activity_from_detail;
        use crate::activity::{Activity, PaymentType};
        use crate::onchain::types::{TransactionDetail, TxDetailOutput, TxDirection};

        fn output(value: u64, address: &str, is_mine: bool) -> TxDetailOutput {
            TxDetailOutput {
                value,
                script_pubkey: "00".to_string(),
                address: Some(address.to_string()),
                is_mine,
            }
        }

        fn detail(
            direction: TxDirection,
            sent: u64,
            received: u64,
            fee: Option<u64>,
            confirmations: u32,
            timestamp: Option<u64>,
            outputs: Vec<TxDetailOutput>,
        ) -> TransactionDetail {
            TransactionDetail {
                txid: "tx_abc".to_string(),
                received,
                sent,
                net: received as i64 - sent as i64,
                amount: 0,
                fee,
                direction,
                block_height: timestamp.map(|_| 800_000),
                timestamp,
                confirmations,
                inputs: vec![],
                outputs,
                size: 200,
                vsize: 150,
                weight: 600,
                fee_rate: fee.map(|f| f as f64 / 150.0),
            }
        }

        fn onchain(act: &Activity) -> &crate::activity::OnchainActivity {
            match act {
                Activity::Onchain(o) => o,
                _ => panic!("expected onchain"),
            }
        }

        #[test]
        fn received_drops_sender_fee_and_uses_owned_address() {
            // Receive-only row that still carries BDK's fee (paid by the sender).
            let d = detail(
                TxDirection::Received,
                0,
                50_000,
                Some(450),
                3,
                Some(1_700_000_000),
                vec![
                    output(50_000, "bc1qowned", true),
                    output(10_000, "bc1qexternal_change", false),
                ],
            );
            let (act, details) = watch_only_activity_from_detail("trezor:nw", &d, 999);
            let o = onchain(&act);
            assert_eq!(o.wallet_id, "trezor:nw");
            assert_eq!(o.id, "tx_abc");
            assert_eq!(o.tx_type, PaymentType::Received);
            assert_eq!(o.value, 50_000);
            assert_eq!(o.fee, 0, "sender's fee must not be attributed to us");
            assert_eq!(o.fee_rate, 0);
            assert_eq!(o.address, "bc1qowned");
            assert!(o.confirmed);
            assert_eq!(o.timestamp, 1_700_000_000);
            // Fee-excluded; sender's fee is not subtracted from our received amount.
            assert_eq!(details.amount_sats, 50_000);
        }

        #[test]
        fn sent_keeps_value_and_fee_separate() {
            // Bitkit renders sent rows as value + fee, so value excludes the fee.
            let d = detail(
                TxDirection::Sent,
                60_000,
                10_000,
                Some(500),
                1,
                Some(1_700_000_000),
                vec![
                    output(49_500, "bc1qdestination", false),
                    output(10_000, "bc1qchange", true),
                ],
            );
            let (act, _d) = watch_only_activity_from_detail("w", &d, 999);
            let o = onchain(&act);
            assert_eq!(o.tx_type, PaymentType::Sent);
            assert_eq!(o.value, 60_000 - 10_000 - 500);
            assert_eq!(o.fee, 500);
            assert_eq!(o.address, "bc1qdestination"); // external output
        }

        #[test]
        fn self_transfer_is_zero_value_plus_fee() {
            // value + fee must equal the true cost (the fee), not double it.
            let d = detail(
                TxDirection::SelfTransfer,
                50_000,
                49_800,
                Some(300),
                2,
                Some(1_700_000_000),
                vec![output(49_800, "bc1qown_change", true)],
            );
            let (act, _d) = watch_only_activity_from_detail("w", &d, 999);
            let o = onchain(&act);
            assert_eq!(o.tx_type, PaymentType::Sent);
            assert_eq!(o.value, 0);
            assert_eq!(o.fee, 300);
        }

        #[test]
        fn unconfirmed_uses_now_and_no_confirm_timestamp() {
            let d = detail(
                TxDirection::Received,
                0,
                10_000,
                None,
                0,
                None,
                vec![output(10_000, "bc1qowned", true)],
            );
            let (act, _d) = watch_only_activity_from_detail("w", &d, 1_234);
            let o = onchain(&act);
            assert!(!o.confirmed);
            assert_eq!(
                o.timestamp, 1_234,
                "positive (now) timestamp for unconfirmed"
            );
            assert_eq!(o.confirm_timestamp, None);
        }

        #[test]
        fn emits_matching_transaction_details() {
            let d = detail(
                TxDirection::Sent,
                60_000,
                0,
                Some(500),
                1,
                Some(1_700_000_000),
                vec![
                    output(59_500, "bc1qdestination", false),
                    output(0, "bc1qopreturnish", false),
                ],
            );
            let (act, details) = watch_only_activity_from_detail("w", &d, 999);
            assert_eq!(details.wallet_id, "w");
            assert_eq!(details.tx_id, onchain(&act).tx_id);
            assert_eq!(details.outputs.len(), 2);
            assert_eq!(details.outputs[0].n, 0);
            assert_eq!(details.outputs[1].n, 1);
            assert_eq!(details.outputs[0].value, 59_500);
            assert_eq!(
                details.outputs[0].scriptpubkey_address.as_deref(),
                Some("bc1qdestination")
            );
            // Fee-excluded: net (-60000) + our fee (500) = -59500, matching the
            // 59500 that actually left the wallet.
            assert_eq!(details.amount_sats, -59_500);
        }
    }

    #[test]
    fn default_gap_limit_is_twenty() {
        use crate::onchain::DEFAULT_GAP_LIMIT;
        assert_eq!(DEFAULT_GAP_LIMIT, 20);
        assert_eq!(crate::get_default_gap_limit(), DEFAULT_GAP_LIMIT);
    }

    mod compose_wallet_cache {
        use crate::modules::onchain::compose::{build_psbt, wallet_from_database};
        use crate::modules::onchain::implementation::{create_wallet, resolve_wallet_setup};
        use crate::modules::onchain::synced_wallet::{AddressIndex, BlockTime, ScanResult};
        use crate::modules::onchain::wallet_cache::{
            cached_wallet_count, contains_key, insert_empty_for_test,
            synced_database_snapshot_with_timeout, WalletCacheKey, MAX_CACHED_WALLETS,
        };
        use crate::modules::onchain::{
            compose_transaction, AccountType, ComposeOutput, ComposeParams, ComposeResult, Network,
            WalletParams,
        };
        use base64::{engine::general_purpose, Engine as _};
        use bitcoin::absolute::LockTime;
        use bitcoin::psbt::Psbt as PartiallySignedTransaction;
        use bitcoin::{Amount, OutPoint, Sequence, Transaction, TxIn, TxOut, Witness};

        /// A server that accepts connections and never answers. Each call must
        /// fail within the socket timeout and release the wallet's lock, so a
        /// second call on the same wallet is not blocked behind the first.
        #[test]
        fn stalled_server_fails_within_timeout_and_releases_wallet() {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("tcp://{}", listener.local_addr().unwrap());
            std::thread::spawn(move || {
                let mut open = Vec::new();
                for stream in listener.incoming() {
                    open.push(stream);
                }
            });
            let sync_setup = setup(None);

            let first = {
                let url = url.clone();
                std::thread::spawn(move || {
                    synced_database_snapshot_with_timeout(&setup(None), &url, 1).map(|_| ())
                })
            };
            std::thread::sleep(std::time::Duration::from_millis(200));
            let started = std::time::Instant::now();
            let second = synced_database_snapshot_with_timeout(&sync_setup, &url, 1);

            assert!(first.join().unwrap().is_err());
            assert!(second.is_err());
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "second call waited {:?}",
                started.elapsed()
            );
        }

        /// The slow test below says that the limit holds.
        #[test]
        fn connections_have_a_time_limit() {
            let config = crate::modules::onchain::implementation::electrum_config();
            assert_eq!(config.timeout(), Some(std::time::Duration::from_secs(30)));
        }

        /// The calls that connect on their own end too when the server never answers.
        #[tokio::test]
        #[ignore = "takes a minute: waits for the time limit of a server that never answers"]
        async fn a_server_that_never_answers_ends_every_call() {
            use crate::modules::onchain::implementation::{broadcast_raw_tx, get_address_info};
            use crate::modules::onchain::BitcoinAddressValidator;

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                let mut open = Vec::new();
                for stream in listener.incoming() {
                    open.push(stream);
                }
            });
            let tx = bitcoin::consensus::encode::serialize_hex(&Transaction {
                version: bitcoin::transaction::Version::TWO,
                lock_time: LockTime::ZERO,
                input: vec![TxIn::default()],
                output: vec![TxOut {
                    value: Amount::from_sat(1_000),
                    script_pubkey: Default::default(),
                }],
            });
            let words = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
            for scheme in ["tcp", "ssl"] {
                let url = format!("{scheme}://{address}");
                let started = std::time::Instant::now();
                let (info, sent, swept) = tokio::join!(
                    get_address_info(REGTEST_ADDR, &url, Some(Network::Regtest)),
                    broadcast_raw_tx(tx.clone(), &url),
                    BitcoinAddressValidator::check_sweepable_balances(
                        words,
                        bitcoin::Network::Regtest,
                        None,
                        &url,
                    ),
                );
                assert!(info.is_err() && sent.is_err() && swept.is_err(), "{scheme}");
                let took = started.elapsed();
                assert!(
                    took < std::time::Duration::from_secs(40),
                    "{scheme}: {took:?}"
                );
            }
        }

        /// Trezor emulator `all all ... all` seed, m/84'/1'/0'.
        const TREZOR_ALL_TPUB: &str = "tpubDCZB6sR48s4T5Cr8qHUYSZEFCQMMHRg8AoVKVmvcAP5bRw7ArDKeoNwKAJujV3xCPkBvXH5ejSgbgyN6kREmF7sMd41NdbuHa8n1DZNxSMg";
        const TREZOR_ALL_FINGERPRINT: &str = "5c9e228d";
        const REGTEST_ADDR: &str = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";

        fn setup(
            fingerprint: Option<&str>,
        ) -> crate::modules::onchain::implementation::WalletSetup {
            resolve_wallet_setup(
                TREZOR_ALL_TPUB,
                Some(Network::Regtest),
                Some(AccountType::NativeSegwit),
                fingerprint,
            )
            .unwrap()
        }

        /// What a sync learned of a wallet with one confirmed 100k sat UTXO at external
        /// index 0, with the internal last index at 3.
        fn funded_database() -> ScanResult {
            let deriver = create_wallet(&setup(None)).unwrap();
            let receive = deriver.get_address(AddressIndex::Peek(0)).unwrap().address;
            let tx = Transaction {
                version: bitcoin::transaction::Version::TWO,
                lock_time: LockTime::ZERO,
                input: vec![TxIn {
                    // Not a coinbase, so the output is spendable right away.
                    previous_output: OutPoint {
                        txid: "1111111111111111111111111111111111111111111111111111111111111111"
                            .parse()
                            .unwrap(),
                        vout: 0,
                    },
                    script_sig: Default::default(),
                    sequence: Sequence::MAX,
                    witness: Witness::new(),
                }],
                output: vec![TxOut {
                    value: Amount::from_sat(100_000),
                    script_pubkey: receive.script_pubkey(),
                }],
            };
            let block_time = BlockTime {
                height: 100,
                timestamp: 1_700_000_000,
            };
            ScanResult::for_test(
                10,
                vec![(tx, Some(block_time))],
                Some(100),
                [Some(0), Some(3)],
            )
        }

        #[test]
        fn copy_database_keeps_wallet_state() {
            let src = wallet_from_database(&setup(None), funded_database()).unwrap();
            let copy = wallet_from_database(&setup(None), src.scan_result()).unwrap();

            for index in [9, 10] {
                let script = src
                    .get_internal_address(AddressIndex::Peek(index))
                    .unwrap()
                    .script_pubkey();
                assert_eq!(copy.is_mine(&script), src.is_mine(&script));
                assert_eq!(copy.is_mine(&script), index == 9);
            }
            assert_eq!(copy.list_unspent(), src.list_unspent());
            assert_eq!(copy.list_unspent().len(), 1);
            assert_eq!(
                format!("{:?}", copy.list_transactions()),
                format!("{:?}", src.list_transactions())
            );
            assert_eq!(copy.list_transactions().len(), 1);
            assert_eq!(copy.scan_result().last_index(), [Some(0), Some(3)]);
            assert_eq!(copy.tip_height(), Some(100));
        }

        #[test]
        fn psbt_from_copy_has_key_origin_and_leaves_source_index() {
            // The cached wallet syncs with origin-less descriptors; signing needs
            // PSBTs built with the fingerprinted ones over a copy of its data.
            let src = wallet_from_database(&setup(None), funded_database()).unwrap();
            let mut wallet =
                wallet_from_database(&setup(Some(TREZOR_ALL_FINGERPRINT)), src.scan_result())
                    .unwrap();
            let outputs = vec![ComposeOutput::Payment {
                address: REGTEST_ADDR.to_string(),
                amount_sats: 10_000,
            }];

            let result =
                build_psbt(&mut wallet, &outputs, 2.0, bitcoin::Network::Regtest, None).unwrap();
            let ComposeResult::Success { psbt, fee, .. } = result else {
                panic!("compose failed: {:?}", result);
            };
            assert!(fee > 0);

            let bytes = general_purpose::STANDARD.decode(psbt).unwrap();
            let psbt = PartiallySignedTransaction::deserialize(&bytes).unwrap();
            let origin = psbt.inputs[0]
                .bip32_derivation
                .values()
                .next()
                .expect("input carries a BIP32 derivation");
            assert_eq!(origin.0.to_string(), TREZOR_ALL_FINGERPRINT);
            assert_eq!(origin.1.to_string(), "84'/1'/0'/0/0");
            // QR signers such as Jade verify input amounts from the full
            // previous transaction, and warn when only the output is given.
            assert!(psbt
                .inputs
                .iter()
                .all(|input| input.non_witness_utxo.is_some()));

            // Change goes to the next internal index and is marked as ours.
            let change_paths: Vec<String> = psbt
                .outputs
                .iter()
                .flat_map(|o| o.bip32_derivation.values())
                .map(|(_, path)| path.to_string())
                .collect();
            assert_eq!(change_paths, vec!["84'/1'/0'/1/4".to_string()]);

            // Building advanced the copy's change index, not the source's.
            assert_eq!(src.scan_result().last_index()[1], Some(3));
            assert_eq!(wallet.scan_result().last_index()[1], Some(4));
        }

        #[test]
        fn cache_key_ignores_fingerprint_but_not_server() {
            let url = "tcp://127.0.0.1:60001";
            let without = WalletCacheKey::new(&setup(None), url);
            assert_eq!(without, WalletCacheKey::new(&setup(None), url));
            assert_ne!(
                without,
                WalletCacheKey::new(&setup(None), "tcp://127.0.0.1:60002")
            );
            let other_type = resolve_wallet_setup(
                TREZOR_ALL_TPUB,
                Some(Network::Regtest),
                Some(AccountType::Taproot),
                None,
            )
            .unwrap();
            assert_ne!(without, WalletCacheKey::new(&other_type, url));
        }

        #[test]
        fn cache_evicts_least_recently_used() {
            let keys: Vec<WalletCacheKey> = (0..=MAX_CACHED_WALLETS)
                .map(|i| WalletCacheKey::new(&setup(None), &format!("tcp://evict-test:{}", i)))
                .collect();
            for key in &keys {
                insert_empty_for_test(key);
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            assert!(cached_wallet_count() <= MAX_CACHED_WALLETS);
            assert!(!contains_key(&keys[0]), "oldest entry should be evicted");
            assert!(contains_key(&keys[MAX_CACHED_WALLETS]));
        }

        /// Composes twice against a live regtest Electrum and prints both
        /// timings. Set `COMPOSE_CACHE_ELECTRUM_URL` to use another server.
        #[tokio::test]
        #[ignore]
        async fn compose_reuses_synced_wallet() {
            let url = std::env::var("COMPOSE_CACHE_ELECTRUM_URL")
                .unwrap_or_else(|_| "ssl://electrs.bitkit.stag0.blocktank.to:9999".to_string());
            let params = |fingerprint: Option<String>| ComposeParams {
                wallet: WalletParams {
                    extended_key: TREZOR_ALL_TPUB.to_string(),
                    electrum_url: url.clone(),
                    fingerprint,
                    network: Some(Network::Regtest),
                    account_type: Some(AccountType::NativeSegwit),
                },
                outputs: vec![ComposeOutput::Payment {
                    address: REGTEST_ADDR.to_string(),
                    amount_sats: 10_000,
                }],
                fee_rates: vec![2.0],
                coin_selection: None,
            };

            let mut fees = vec![];
            for (label, fingerprint) in [
                ("cold, no fingerprint", None),
                ("warm, no fingerprint", None),
                (
                    "warm, fingerprint",
                    Some(TREZOR_ALL_FINGERPRINT.to_string()),
                ),
            ] {
                let start = std::time::Instant::now();
                let results = compose_transaction(params(fingerprint)).await;
                println!("compose {}: {:?}", label, start.elapsed());
                match &results[0] {
                    ComposeResult::Success { fee, .. } => fees.push(*fee),
                    ComposeResult::Error { error } => panic!("compose failed: {}", error),
                }
            }
            assert!(fees.windows(2).all(|w| w[0] == w[1]), "fees: {:?}", fees);
            assert!(contains_key(&WalletCacheKey::new(&setup(None), &url)));
        }
    }
}
