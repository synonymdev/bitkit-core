//! The wallet must give the addresses ldk-node gives for the same seed. They are checked
//! against a derivation written here from the BIPs with rust-bitcoin alone, and against
//! fixed vectors.

use bitcoin::bip32::{DerivationPath, Xpriv, Xpub};
use bitcoin::key::{CompressedPublicKey, Secp256k1};
use bitcoin::{Address, Network};
use std::str::FromStr;

use super::super::descriptors::{account_descriptors, derive_account_xpub_string, Seed};
use super::super::types::*;
use super::support::*;
use super::vectors::PINNED_VECTORS;

fn bip39_seed(passphrase: Option<&str>) -> [u8; 64] {
    bip39::Mnemonic::parse(MNEMONIC)
        .unwrap()
        .to_seed(passphrase.unwrap_or(""))
}

fn coin_type(network: Network) -> u32 {
    if network == Network::Bitcoin {
        0
    } else {
        1
    }
}

/// `m/purpose'/coin'/account'/keychain/index`, straight from BIP 44/49/84/86.
fn independent_address(
    seed: &[u8; 64],
    network: Network,
    address_type: OnchainAddressType,
    account_index: u32,
    keychain: OnchainKeychainKind,
    index: u32,
) -> String {
    let secp = Secp256k1::new();
    let purpose = match address_type {
        OnchainAddressType::Legacy => 44,
        OnchainAddressType::NestedSegwit => 49,
        OnchainAddressType::NativeSegwit => 84,
        OnchainAddressType::Taproot => 86,
    };
    let change = match keychain {
        OnchainKeychainKind::External => 0,
        OnchainKeychainKind::Internal => 1,
    };
    let path = DerivationPath::from_str(&format!(
        "m/{purpose}'/{}'/{account_index}'/{change}/{index}",
        coin_type(network)
    ))
    .unwrap();
    let key = Xpriv::new_master(network, seed)
        .unwrap()
        .derive_priv(&secp, &path)
        .unwrap();
    let public = CompressedPublicKey::from_private_key(&secp, &key.to_priv()).unwrap();
    match address_type {
        OnchainAddressType::Legacy => Address::p2pkh(public, network),
        OnchainAddressType::NestedSegwit => Address::p2shwpkh(&public, network),
        OnchainAddressType::NativeSegwit => Address::p2wpkh(&public, network),
        OnchainAddressType::Taproot => {
            Address::p2tr(&secp, public.0.x_only_public_key().0, None, network)
        }
    }
    .to_string()
}

fn independent_xpub(
    seed: &[u8; 64],
    network: Network,
    address_type: OnchainAddressType,
    account_index: u32,
) -> String {
    let secp = Secp256k1::new();
    let path = DerivationPath::from_str(&format!(
        "m/{}'/{}'/{account_index}'",
        address_type.bip_purpose(),
        coin_type(network)
    ))
    .unwrap();
    let key = Xpriv::new_master(network, seed)
        .unwrap()
        .derive_priv(&secp, &path)
        .unwrap();
    Xpub::from_priv(&secp, &key).to_string()
}

const TYPES: [OnchainAddressType; 4] = [
    OnchainAddressType::Legacy,
    OnchainAddressType::NestedSegwit,
    OnchainAddressType::NativeSegwit,
    OnchainAddressType::Taproot,
];
const KEYCHAINS: [OnchainKeychainKind; 2] =
    [OnchainKeychainKind::External, OnchainKeychainKind::Internal];
const ACCOUNTS: [u32; 3] = [0, 1, 7];
const INDEXES: [u32; 5] = [0, 1, 2, 19, 1000];

/// Opens a wallet with every address type at accounts 0, 1 and 7.
fn open_all(
    dir: &std::path::Path,
    network: Network,
    passphrase: Option<&str>,
) -> std::sync::Arc<super::super::wallet::OnchainWallet> {
    let seed_bytes = bip39_seed(passphrase);
    let mut accounts = Vec::new();
    for address_type in TYPES {
        for account_index in [1, 7] {
            accounts.push(OnchainWalletAccountConfig {
                address_type,
                account_index,
                xpub: independent_xpub(&seed_bytes, network, address_type, account_index),
            });
        }
    }
    let config = OnchainWalletConfig {
        address_type: OnchainAddressType::NativeSegwit,
        address_types_to_monitor: TYPES.to_vec(),
        onchain_wallet_accounts: accounts,
        include_untrusted_pending_in_spendable: false,
    };
    std::sync::Arc::new(
        super::super::wallet::OnchainWallet::open_with_seed(
            Seed::from_mnemonic(MNEMONIC, passphrase).unwrap(),
            network,
            config,
            SERVER.to_string(),
            dir.to_str().unwrap().to_string(),
            FakeChain::new().connector(),
        )
        .unwrap(),
    )
}

async fn wallet_address(
    wallet: &std::sync::Arc<super::super::wallet::OnchainWallet>,
    address_type: OnchainAddressType,
    account_index: u32,
    keychain: OnchainKeychainKind,
    index: u32,
) -> String {
    wallet
        .clone()
        .address_info_for_account_at_index(address_type, account_index, keychain, index)
        .await
        .unwrap()
        .address
}

#[tokio::test]
async fn every_account_matches_an_independent_bip_derivation() {
    for network in [Network::Bitcoin, Network::Regtest, Network::Testnet] {
        for passphrase in [None, Some("TREZOR")] {
            let dir = tempfile::tempdir().unwrap();
            let wallet = open_all(dir.path(), network, passphrase);
            let seed_bytes = bip39_seed(passphrase);
            for address_type in TYPES {
                for account_index in ACCOUNTS {
                    for keychain in KEYCHAINS {
                        for index in INDEXES {
                            assert_eq!(
                                wallet_address(&wallet, address_type, account_index, keychain, index)
                                    .await,
                                independent_address(
                                    &seed_bytes,
                                    network,
                                    address_type,
                                    account_index,
                                    keychain,
                                    index
                                ),
                                "{network} {passphrase:?} {address_type:?} account {account_index} {keychain:?} {index}"
                            );
                        }
                    }
                    assert_eq!(
                        wallet
                            .clone()
                            .export_onchain_wallet_account_xpub(address_type, account_index)
                            .await
                            .unwrap(),
                        independent_xpub(&seed_bytes, network, address_type, account_index)
                    );
                }
                // A batch gives the same addresses as single lookups.
                let batch = wallet
                    .clone()
                    .address_infos_for_account(address_type, 7, OnchainKeychainKind::External, 0, 3)
                    .await
                    .unwrap();
                assert_eq!(batch.len(), 3);
                for info in batch {
                    assert_eq!(info.keychain, OnchainKeychainKind::External);
                    assert_eq!(
                        info.address,
                        independent_address(
                            &seed_bytes,
                            network,
                            address_type,
                            7,
                            OnchainKeychainKind::External,
                            info.index
                        )
                    );
                }
            }
        }
    }
}

use OnchainAddressType::{Legacy, NativeSegwit, NestedSegwit, Taproot};
use OnchainKeychainKind::{External, Internal};

pub(super) type Vector = (
    Network,
    Option<&'static str>,
    OnchainAddressType,
    u32,
    OnchainKeychainKind,
    u32,
    &'static str,
);

/// Published vectors for the test mnemonic: BIP 84 and BIP 86 list theirs, BIP 49 lists the
/// testnet one, and the BIP 44 ones are the first addresses every wallet shows for it.
#[rustfmt::skip]
const PUBLISHED_VECTORS: &[Vector] = &[
    (Network::Bitcoin, None, NativeSegwit, 0, External, 0, "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu"),
    (Network::Bitcoin, None, NativeSegwit, 0, External, 1, "bc1qnjg0jd8228aq7egyzacy8cys3knf9xvrerkf9g"),
    (Network::Bitcoin, None, NativeSegwit, 0, Internal, 0, "bc1q8c6fshw2dlwun7ekn9qwf37cu2rn755upcp6el"),
    (Network::Bitcoin, None, Taproot, 0, External, 0, "bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr"),
    (Network::Bitcoin, None, Taproot, 0, External, 1, "bc1p4qhjn9zdvkux4e44uhx8tc55attvtyu358kutcqkudyccelu0was9fqzwh"),
    (Network::Bitcoin, None, Taproot, 0, Internal, 0, "bc1p3qkhfews2uk44qtvauqyr2ttdsw7svhkl9nkm9s9c3x4ax5h60wqwruhk7"),
    (Network::Testnet, None, NestedSegwit, 0, External, 0, "2Mww8dCYPUpKHofjgcXcBCEGmniw9CoaiD2"),
    (Network::Bitcoin, None, NestedSegwit, 0, External, 0, "37VucYSaXLCAsxYyAPfbSi9eh4iEcbShgf"),
    (Network::Bitcoin, None, Legacy, 0, External, 0, "1LqBGSKuX5yYUonjxT5qGfpUsXKYYWeabA"),
    (Network::Bitcoin, None, Legacy, 0, Internal, 0, "1J3J6EvPrv8q6AC3VCjWV45Uf3nssNMRtH"),
];

async fn assert_vectors(vectors: &[Vector]) {
    let mut wallets = Vec::new();
    for (network, passphrase, address_type, account_index, keychain, index, expected) in vectors {
        let key = (*network, *passphrase);
        if !wallets.iter().any(|(known, _, _)| *known == key) {
            let dir = tempfile::tempdir().unwrap();
            let wallet = open_all(dir.path(), *network, *passphrase);
            wallets.push((key, wallet, dir));
        }
        let (_, wallet, _) = wallets.iter().find(|(known, _, _)| *known == key).unwrap();
        assert_eq!(
            &wallet_address(wallet, *address_type, *account_index, *keychain, *index).await,
            expected,
            "{network} {passphrase:?} {address_type:?} account {account_index} {keychain:?} {index}"
        );
    }
}

#[tokio::test]
async fn addresses_match_published_bip_vectors() {
    assert_vectors(PUBLISHED_VECTORS).await;
}

#[tokio::test]
async fn addresses_match_pinned_vectors() {
    assert_eq!(PINNED_VECTORS.len(), 96);
    assert_vectors(PINNED_VECTORS).await;
}

#[test]
fn derived_account_descriptors_name_the_account_in_their_origin() {
    let seed = seed(MNEMONIC, None);
    let account = OnchainWalletAccount {
        address_type: OnchainAddressType::NativeSegwit,
        account_index: 7,
    };
    let ((external, _), (internal, _)) =
        account_descriptors(&seed, Network::Regtest, account).unwrap();
    let xpub =
        derive_account_xpub_string(&seed, Network::Regtest, account.address_type, 7).unwrap();
    assert!(external.to_string().contains("/84'/1'/7'"), "{external}");
    assert!(internal.to_string().contains("/84'/1'/7'"), "{internal}");
    assert!(external.to_string().contains(&xpub));
    // The public descriptor never prints a private key.
    assert!(!external.to_string().contains("prv"));
}

#[test]
fn account_index_above_the_hardened_range_is_refused() {
    let seed = seed(MNEMONIC, None);
    assert_eq!(
        derive_account_xpub_string(
            &seed,
            Network::Bitcoin,
            OnchainAddressType::Taproot,
            MAX_ONCHAIN_WALLET_ACCOUNT_INDEX + 1
        ),
        Err(OnchainWalletError::InvalidIndex)
    );
    assert!(derive_account_xpub_string(
        &seed,
        Network::Bitcoin,
        OnchainAddressType::Taproot,
        MAX_ONCHAIN_WALLET_ACCOUNT_INDEX
    )
    .is_ok());
}

#[test]
fn seed_id_depends_on_mnemonic_and_passphrase_only() {
    let plain = seed(MNEMONIC, None).seed_id().unwrap();
    assert_eq!(plain, seed(MNEMONIC, Some("")).seed_id().unwrap());
    assert_ne!(plain, seed(MNEMONIC, Some("TREZOR")).seed_id().unwrap());
    assert_ne!(plain, seed(OTHER_MNEMONIC, None).seed_id().unwrap());
    assert_eq!(plain.len(), 64);
}

#[test]
fn a_bad_mnemonic_error_does_not_quote_the_phrase() {
    let error = Seed::from_mnemonic("abandon abandon secretword", None)
        .err()
        .unwrap();
    assert_eq!(error, OnchainWalletError::InvalidMnemonic);
    assert!(!format!("{error} {error:?}").contains("secretword"));
}

use super::super::errors::OnchainWalletError;
