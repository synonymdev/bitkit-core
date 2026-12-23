//! Keys and descriptors, the same ones as ldk-node's `src/builder.rs`, so a seed gives the same
//! addresses under both.

use bdk_wallet::descriptor::IntoWalletDescriptor;
use bdk_wallet::keys::KeyMap;
use bdk_wallet::miniscript::descriptor::DescriptorPublicKey;
use bdk_wallet::miniscript::Descriptor;
use bdk_wallet::template::{Bip44, Bip49, Bip84, Bip86, P2Pkh, P2Wpkh, P2Wpkh_P2Sh, P2TR};
use bdk_wallet::KeychainKind;
use bitcoin::bip32::{ChildNumber, DerivationPath, Xpriv, Xpub};
use bitcoin::hashes::{sha256, Hash, HashEngine};
use bitcoin::key::Secp256k1;
use bitcoin::Network;
use zeroize::{Zeroize, Zeroizing};

use super::errors::OnchainWalletError;
use super::types::{OnchainAddressType, OnchainWalletAccount, MAX_ONCHAIN_WALLET_ACCOUNT_INDEX};

const SEED_LEN: usize = 64;

pub(super) type AccountDescriptor = (Descriptor<DescriptorPublicKey>, KeyMap);

/// The BIP 39 seed. Zeroed on drop, and never printed.
pub(super) struct Seed(Zeroizing<[u8; SEED_LEN]>);

impl Seed {
    /// The caller owns the mnemonic and passphrase and zeroes them.
    pub(super) fn from_mnemonic(
        mnemonic: &str,
        passphrase: Option<&str>,
    ) -> Result<Self, OnchainWalletError> {
        // The parse error can quote a word of the phrase, so it is dropped.
        let mut parsed =
            bip39::Mnemonic::parse(mnemonic).map_err(|_| OnchainWalletError::InvalidMnemonic)?;
        let seed = Zeroizing::new(parsed.to_seed(passphrase.unwrap_or("")));
        parsed.zeroize();
        Ok(Self(seed))
    }

    pub(super) fn master_xprv(&self, network: Network) -> Result<Xpriv, OnchainWalletError> {
        Xpriv::new_master(network, self.0.as_slice())
            .map_err(|_| OnchainWalletError::internal("the seed gives no master key"))
    }

    /// Names the seed in the store without revealing a key: a tagged hash of the master public
    /// key and chain code.
    pub(super) fn seed_id(&self) -> Result<String, OnchainWalletError> {
        // The network only changes how a key is printed, so one id serves all of them.
        let master = self.master_xprv(Network::Bitcoin)?;
        let xpub = Xpub::from_priv(&Secp256k1::new(), &master);
        let mut engine = sha256::Hash::engine();
        engine.input(b"bitkit-core/onchain-wallet/seed-id/v1");
        engine.input(&xpub.public_key.serialize());
        engine.input(xpub.chain_code.as_bytes());
        Ok(sha256::Hash::from_engine(engine).to_string())
    }
}

/// BIP 44 coin type: `0'` for mainnet, `1'` for every test network.
pub(super) fn bip_coin_type(network: Network) -> u32 {
    match network {
        Network::Bitcoin => 0,
        _ => 1,
    }
}

fn hardened(index: u32) -> Result<ChildNumber, OnchainWalletError> {
    ChildNumber::from_hardened_idx(index).map_err(|_| OnchainWalletError::InvalidIndex)
}

fn account_derivation_path(
    address_type: OnchainAddressType,
    network: Network,
    account_index: u32,
) -> Result<DerivationPath, OnchainWalletError> {
    if account_index > MAX_ONCHAIN_WALLET_ACCOUNT_INDEX {
        return Err(OnchainWalletError::InvalidIndex);
    }
    Ok(DerivationPath::from(vec![
        hardened(address_type.bip_purpose())?,
        hardened(bip_coin_type(network))?,
        hardened(account_index)?,
    ]))
}

fn account_keychain_derivation_path(
    address_type: OnchainAddressType,
    network: Network,
    account_index: u32,
    keychain: KeychainKind,
) -> Result<DerivationPath, OnchainWalletError> {
    let keychain_index = match keychain {
        KeychainKind::External => 0,
        KeychainKind::Internal => 1,
    };
    let path = account_derivation_path(address_type, network, account_index)?;
    Ok(path.child(
        ChildNumber::from_normal_idx(keychain_index)
            .map_err(|_| OnchainWalletError::InvalidIndex)?,
    ))
}

/// The account-level xpub at `m/purpose'/coin_type'/account_index'`, printed for `network`.
pub(super) fn derive_account_xpub_string(
    seed: &Seed,
    network: Network,
    address_type: OnchainAddressType,
    account_index: u32,
) -> Result<String, OnchainWalletError> {
    let secp = Secp256k1::new();
    let path = account_derivation_path(address_type, network, account_index)?;
    let account_xprv = seed
        .master_xprv(network)?
        .derive_priv(&secp, &path)
        .map_err(|_| OnchainWalletError::internal("account key derivation failed"))?;
    Ok(Xpub::from_priv(&secp, &account_xprv).to_string())
}

/// The receive and change descriptors of an account, with their private keys.
///
/// Account 0 uses the `BipXX(master)` templates. Other accounts use the single-key templates
/// with the full path from the master key, so the origin in the descriptor names the real
/// account index. Both are what ldk-node builds.
pub(super) fn account_descriptors(
    seed: &Seed,
    network: Network,
    account: OnchainWalletAccount,
) -> Result<(AccountDescriptor, AccountDescriptor), OnchainWalletError> {
    if account.account_index > MAX_ONCHAIN_WALLET_ACCOUNT_INDEX {
        return Err(OnchainWalletError::InvalidIndex);
    }
    let secp = Secp256k1::new();
    let master = seed.master_xprv(network)?;
    let build = |keychain: KeychainKind| -> Result<AccountDescriptor, OnchainWalletError> {
        let descriptor = if account.account_index == 0 {
            match account.address_type {
                OnchainAddressType::Legacy => {
                    Bip44(master, keychain).into_wallet_descriptor(&secp, network)
                }
                OnchainAddressType::NestedSegwit => {
                    Bip49(master, keychain).into_wallet_descriptor(&secp, network)
                }
                OnchainAddressType::NativeSegwit => {
                    Bip84(master, keychain).into_wallet_descriptor(&secp, network)
                }
                OnchainAddressType::Taproot => {
                    Bip86(master, keychain).into_wallet_descriptor(&secp, network)
                }
            }
        } else {
            let key = (
                master,
                account_keychain_derivation_path(
                    account.address_type,
                    network,
                    account.account_index,
                    keychain,
                )?,
            );
            match account.address_type {
                OnchainAddressType::Legacy => P2Pkh(key).into_wallet_descriptor(&secp, network),
                OnchainAddressType::NestedSegwit => {
                    P2Wpkh_P2Sh(key).into_wallet_descriptor(&secp, network)
                }
                OnchainAddressType::NativeSegwit => {
                    P2Wpkh(key).into_wallet_descriptor(&secp, network)
                }
                OnchainAddressType::Taproot => P2TR(key).into_wallet_descriptor(&secp, network),
            }
        };
        // A descriptor error can print the descriptor, private key included, so it is dropped.
        descriptor.map_err(|_| OnchainWalletError::internal("descriptor could not be built"))
    };
    Ok((
        build(KeychainKind::External)?,
        build(KeychainKind::Internal)?,
    ))
}
