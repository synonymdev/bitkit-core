use super::UrError;
use crate::modules::jade::{JadeAccount, JadeAccountExport, JadeAddressVariant};
use bitcoin::bip32::{ChainCode, ChildNumber, Fingerprint, Xpub};
use bitcoin::secp256k1::PublicKey;
use bitcoin::NetworkKind;
use minicbor::data::Type;
use minicbor::Decoder;

const TAG_CRYPTO_HDKEY: u64 = 303;
const TAG_CRYPTO_KEYPATH: u64 = 304;
const TAG_CRYPTO_COIN_INFO: u64 = 305;
const TAG_CRYPTO_OUTPUT: u64 = 308;
const TAG_SCRIPT_HASH: u64 = 400;
const TAG_PUBLIC_KEY_HASH: u64 = 403;
const TAG_WITNESS_PUBLIC_KEY_HASH: u64 = 404;
const TAG_TAPROOT: u64 = 409;

/// Parse the account a Jade shows under Options > Wallet > Export Xpub.
///
/// Takes the CBOR of a decoded `ur:crypto-account`. Jade's encoding leaves out
/// the `crypto-output` tag (308) around each descriptor, which strict decoders
/// reject, so the tag is optional here. Each export carries one single-signature
/// account; the xpub comes back in the same `xpub`/`tpub` form the Bluetooth
/// export (`jade_get_account_export`) returns.
#[uniffi::export]
pub fn jade_parse_account_export(cbor: Vec<u8>) -> Result<JadeAccountExport, UrError> {
    let mut decoder = Decoder::new(&cbor);
    let entries = decoder
        .map()
        .map_err(invalid)?
        .ok_or_else(|| reject("indefinite map"))?;

    let mut master_fingerprint = None;
    let mut accounts = Vec::new();
    for _ in 0..entries {
        match decoder.u32().map_err(invalid)? {
            1 => {
                master_fingerprint = Some(Fingerprint::from(
                    decoder.u32().map_err(invalid)?.to_be_bytes(),
                ))
            }
            2 => {
                let count = decoder
                    .array()
                    .map_err(invalid)?
                    .ok_or_else(|| reject("indefinite array"))?;
                for _ in 0..count {
                    accounts.push(parse_output(&mut decoder)?);
                }
            }
            _ => decoder.skip().map_err(invalid)?,
        }
    }
    if decoder.position() != cbor.len() {
        return Err(reject("trailing data"));
    }

    let master_fingerprint = master_fingerprint.ok_or_else(|| reject("no master fingerprint"))?;
    let account_index = accounts
        .first()
        .map(|(_, index)| *index)
        .ok_or_else(|| reject("no account"))?;
    let mut parsed = Vec::with_capacity(accounts.len());
    for (account, index) in accounts {
        if account
            .source_fingerprint
            .is_some_and(|source| source != master_fingerprint)
        {
            return Err(reject("key origin is not the master fingerprint"));
        }
        if index != account_index {
            return Err(reject("accounts with different account numbers"));
        }
        parsed.push(account.account);
    }

    Ok(JadeAccountExport {
        master_fingerprint: master_fingerprint.to_string(),
        account_index,
        accounts: parsed,
    })
}

struct ParsedAccount {
    account: JadeAccount,
    source_fingerprint: Option<Fingerprint>,
}

fn parse_output(decoder: &mut Decoder<'_>) -> Result<(ParsedAccount, u32), UrError> {
    let mut tags = Vec::new();
    loop {
        match decoder.tag().map_err(invalid)?.as_u64() {
            TAG_CRYPTO_HDKEY => break,
            TAG_CRYPTO_OUTPUT if tags.is_empty() => {}
            value => tags.push(value),
        }
    }
    let variant = match tags.as_slice() {
        [TAG_PUBLIC_KEY_HASH] => JadeAddressVariant::Pkh,
        [TAG_WITNESS_PUBLIC_KEY_HASH] => JadeAddressVariant::Wpkh,
        [TAG_SCRIPT_HASH, TAG_WITNESS_PUBLIC_KEY_HASH] => JadeAddressVariant::ShWpkh,
        [TAG_TAPROOT] => JadeAddressVariant::Tr,
        _ => return Err(reject("not a single-signature account")),
    };
    let key = parse_hdkey(decoder)?;

    let purpose = match variant {
        JadeAddressVariant::Pkh => 44,
        JadeAddressVariant::ShWpkh => 49,
        JadeAddressVariant::Wpkh => 84,
        JadeAddressVariant::Tr => 86,
    };
    let [(purpose_index, true), (coin_type, true), (account_index, true)] = key.path.as_slice()
    else {
        return Err(reject("key path is not purpose'/coin'/account'"));
    };
    if *purpose_index != purpose {
        return Err(reject("key path purpose does not match the script type"));
    }
    let network = match coin_type {
        0 => NetworkKind::Main,
        1 => NetworkKind::Test,
        _ => return Err(reject("unknown coin type")),
    };
    if key
        .testnet
        .is_some_and(|testnet| testnet != (network == NetworkKind::Test))
    {
        return Err(reject("network does not match the coin type"));
    }
    if key.depth.is_some_and(|depth| depth != 3) {
        return Err(reject("key depth is not an account"));
    }

    let xpub = Xpub {
        network,
        depth: 3,
        parent_fingerprint: key
            .parent_fingerprint
            .ok_or_else(|| reject("no parent fingerprint"))?,
        child_number: ChildNumber::from_hardened_idx(*account_index)
            .map_err(|_| reject("invalid account number"))?,
        public_key: key.public_key,
        chain_code: key.chain_code,
    };

    Ok((
        ParsedAccount {
            account: JadeAccount {
                variant,
                xpub: xpub.to_string(),
                derivation_path: format!("m/{purpose}'/{coin_type}'/{account_index}'"),
            },
            source_fingerprint: key.source_fingerprint,
        },
        *account_index,
    ))
}

struct HdKey {
    public_key: PublicKey,
    chain_code: ChainCode,
    testnet: Option<bool>,
    path: Vec<(u32, bool)>,
    source_fingerprint: Option<Fingerprint>,
    depth: Option<u32>,
    parent_fingerprint: Option<Fingerprint>,
}

fn parse_hdkey(decoder: &mut Decoder<'_>) -> Result<HdKey, UrError> {
    let entries = decoder
        .map()
        .map_err(invalid)?
        .ok_or_else(|| reject("indefinite map"))?;
    let mut public_key = None;
    let mut chain_code = None;
    let mut testnet = None;
    let mut path = None;
    let mut source_fingerprint = None;
    let mut depth = None;
    let mut parent_fingerprint = None;
    for _ in 0..entries {
        match decoder.u32().map_err(invalid)? {
            2 => {
                if decoder.bool().map_err(invalid)? {
                    return Err(reject("private key"));
                }
            }
            3 => {
                let key = decoder.bytes().map_err(invalid)?;
                public_key =
                    Some(PublicKey::from_slice(key).map_err(|_| reject("invalid public key"))?);
            }
            4 => {
                let code: [u8; 32] = decoder
                    .bytes()
                    .map_err(invalid)?
                    .try_into()
                    .map_err(|_| reject("invalid chain code"))?;
                chain_code = Some(ChainCode::from(code));
            }
            5 => {
                expect_tag(decoder, TAG_CRYPTO_COIN_INFO)?;
                let entries = decoder
                    .map()
                    .map_err(invalid)?
                    .ok_or_else(|| reject("indefinite map"))?;
                for _ in 0..entries {
                    match decoder.u32().map_err(invalid)? {
                        1 if decoder.u32().map_err(invalid)? != 0 => {
                            return Err(reject("not a bitcoin key"))
                        }
                        2 => {
                            testnet = match decoder.u32().map_err(invalid)? {
                                0 => Some(false),
                                1 => Some(true),
                                _ => return Err(reject("unknown network")),
                            }
                        }
                        1 => {}
                        _ => decoder.skip().map_err(invalid)?,
                    }
                }
            }
            6 => {
                expect_tag(decoder, TAG_CRYPTO_KEYPATH)?;
                let entries = decoder
                    .map()
                    .map_err(invalid)?
                    .ok_or_else(|| reject("indefinite map"))?;
                for _ in 0..entries {
                    match decoder.u32().map_err(invalid)? {
                        1 => path = Some(parse_components(decoder)?),
                        2 => {
                            source_fingerprint = Some(Fingerprint::from(
                                decoder.u32().map_err(invalid)?.to_be_bytes(),
                            ))
                        }
                        3 => depth = Some(decoder.u32().map_err(invalid)?),
                        _ => decoder.skip().map_err(invalid)?,
                    }
                }
            }
            8 => {
                parent_fingerprint = Some(Fingerprint::from(
                    decoder.u32().map_err(invalid)?.to_be_bytes(),
                ))
            }
            _ => decoder.skip().map_err(invalid)?,
        }
    }
    Ok(HdKey {
        public_key: public_key.ok_or_else(|| reject("no public key"))?,
        chain_code: chain_code.ok_or_else(|| reject("no chain code"))?,
        testnet,
        path: path.ok_or_else(|| reject("no key path"))?,
        source_fingerprint,
        depth,
        parent_fingerprint,
    })
}

fn parse_components(decoder: &mut Decoder<'_>) -> Result<Vec<(u32, bool)>, UrError> {
    let count = decoder
        .array()
        .map_err(invalid)?
        .ok_or_else(|| reject("indefinite array"))?;
    if count % 2 != 0 {
        return Err(reject(
            "key path components are not index and hardened pairs",
        ));
    }
    (0..count / 2)
        .map(|_| {
            if !matches!(
                decoder.datatype().map_err(invalid)?,
                Type::U8 | Type::U16 | Type::U32
            ) {
                return Err(reject("wildcard or range in key path"));
            }
            Ok((
                decoder.u32().map_err(invalid)?,
                decoder.bool().map_err(invalid)?,
            ))
        })
        .collect()
}

fn expect_tag(decoder: &mut Decoder<'_>, expected: u64) -> Result<(), UrError> {
    match decoder.tag().map_err(invalid)?.as_u64() {
        value if value == expected => Ok(()),
        other => Err(reject(&format!("expected tag {expected}, found {other}"))),
    }
}

fn invalid(error: minicbor::decode::Error) -> UrError {
    reject(&error.to_string())
}

fn reject(reason: &str) -> UrError {
    UrError::InvalidJadeExport {
        reason: reason.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::bip32::{DerivationPath, Xpriv};
    use bitcoin::secp256k1::Secp256k1;
    use minicbor::data::Tag;
    use proptest::prelude::*;
    use std::str::FromStr;

    // Vectors from Blockstream's ur-c (tests/account.c), which reads Jade's export.
    const MAINNET: &str = "a2011ae3ebcc790281d90194d9012fa40358210354de5de4043b72d3e7529d57fc4e798bbf371478ada068eb20c84d3e45e14dea0458200977e5bab6742423edc8a588c061ce96a1bdf6dc15016db3f3b7bb62c180c6f706d90130a301861854f500f501f5021ae3ebcc790303081a810d05a0";
    const TESTNET: &str = "a2011ae3ebcc790281d90194d9012fa5035821031cdc14e10468906090ab0a43ee58357e3c67cefaf98bbd942a6b17ab0db33c3f0458205f1909e00dbca8835ed242f0ccd968f14bb01403b4fdf91d0c07ffb55bcddbe805d90131a20100020106d90130a301861854f501f501f5021ae3ebcc790303081a5f5ef8b6";

    fn hex(value: &str) -> Vec<u8> {
        (0..value.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&value[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn parses_jade_mainnet_export() {
        let export = jade_parse_account_export(hex(MAINNET)).unwrap();
        assert_eq!(export.master_fingerprint, "e3ebcc79");
        assert_eq!(export.account_index, 1);
        assert_eq!(export.accounts.len(), 1);
        let account = &export.accounts[0];
        assert_eq!(account.variant, JadeAddressVariant::Wpkh);
        assert_eq!(account.derivation_path, "m/84'/0'/1'");
        assert_eq!(
            account.xpub,
            "xpub6CbnTfaeNsCD1nUCyoVq9k4L7TdZ88ai4b9CMRh4R1sbPYGRTUubBmBrA1iejEGfxprJ4LHufCk9kjfHKpZob4vMhqUjpkv1cVjzQVyV2sf"
        );
    }

    #[test]
    fn parses_jade_testnet_export() {
        let export = jade_parse_account_export(hex(TESTNET)).unwrap();
        assert_eq!(export.master_fingerprint, "e3ebcc79");
        let account = &export.accounts[0];
        assert_eq!(account.derivation_path, "m/84'/1'/1'");
        assert_eq!(
            account.xpub,
            "tpubDCj4DJ2igAAqHHku5UaNj3PJ1wUuvuKm4hgAMn2yv5iCT7P7WB913LuivgJKYV5QvzkJb8T395Y5i9fVBcupJb5fbt6TM4TWaA67TxsVwZM"
        );
    }

    #[test]
    fn rejects_trailing_data() {
        let mut cbor = hex(MAINNET);
        cbor.push(0);
        assert!(jade_parse_account_export(cbor).is_err());
    }

    #[test]
    fn accepts_the_standard_crypto_output_tag() {
        let cbor = hex(&MAINNET.replace("0281d90194", "0281d90134d90194"));
        let export = jade_parse_account_export(cbor).unwrap();
        assert_eq!(export.accounts[0].variant, JadeAddressVariant::Wpkh);
    }

    #[test]
    fn rejects_a_script_type_its_path_does_not_match() {
        // Tagged legacy (403) over the native segwit path m/84'.
        assert!(
            jade_parse_account_export(hex(&MAINNET.replace("d90194d9012f", "d90193d9012f")))
                .is_err()
        );
    }

    #[test]
    fn rejects_a_network_its_coin_type_does_not_match() {
        // Coin info says mainnet over the testnet path m/84'/1'.
        assert!(
            jade_parse_account_export(hex(&TESTNET.replace("a201000201", "a201000200"))).is_err()
        );
    }

    #[test]
    fn rejects_an_unknown_network() {
        assert!(
            jade_parse_account_export(hex(&TESTNET.replace("a201000201", "a201000202"))).is_err()
        );
    }

    #[test]
    fn rejects_a_key_origin_from_another_wallet() {
        let cbor = hex(&MAINNET.replace("f5021ae3ebcc7903", "f5021a0000000103"));
        assert!(jade_parse_account_export(cbor).is_err());
    }

    #[test]
    fn rejects_multisig() {
        // The same account tagged as multisig P2WSH (401).
        let cbor = hex(&MAINNET.replace("d90194d9012f", "d90191d9012f"));
        assert!(jade_parse_account_export(cbor).is_err());
    }

    /// Encodes an account the way Jade's `bcur_build_cbor_crypto_account` does.
    fn jade_encode(
        variant: JadeAddressVariant,
        seed: &[u8],
        account: u32,
        testnet: bool,
    ) -> (Vec<u8>, Xpub, Fingerprint) {
        let secp = Secp256k1::new();
        let network = if testnet {
            NetworkKind::Test
        } else {
            NetworkKind::Main
        };
        let root = Xpriv::new_master(network, seed).unwrap();
        let fingerprint = root.fingerprint(&secp);
        let purpose = match variant {
            JadeAddressVariant::Pkh => 44,
            JadeAddressVariant::ShWpkh => 49,
            JadeAddressVariant::Wpkh => 84,
            JadeAddressVariant::Tr => 86,
        };
        let coin = u32::from(testnet);
        let path = DerivationPath::from_str(&format!("m/{purpose}'/{coin}'/{account}'")).unwrap();
        let xpub = Xpub::from_priv(&secp, &root.derive_priv(&secp, &path).unwrap());

        let mut e = minicbor::Encoder::new(Vec::new());
        e.map(2)
            .unwrap()
            .u32(1)
            .unwrap()
            .u32(u32::from_be_bytes(fingerprint.to_bytes()))
            .unwrap();
        e.u32(2).unwrap().array(1).unwrap();
        let tags: &[u64] = match variant {
            JadeAddressVariant::Pkh => &[403],
            JadeAddressVariant::ShWpkh => &[400, 404],
            JadeAddressVariant::Wpkh => &[404],
            JadeAddressVariant::Tr => &[409],
        };
        for tag in tags {
            e.tag(Tag::new(*tag)).unwrap();
        }
        e.tag(Tag::new(303)).unwrap();
        e.map(if testnet { 5 } else { 4 }).unwrap();
        e.u32(3)
            .unwrap()
            .bytes(&xpub.public_key.serialize())
            .unwrap();
        e.u32(4).unwrap().bytes(xpub.chain_code.as_bytes()).unwrap();
        if testnet {
            e.u32(5).unwrap().tag(Tag::new(305)).unwrap();
            e.map(2)
                .unwrap()
                .u32(1)
                .unwrap()
                .u32(0)
                .unwrap()
                .u32(2)
                .unwrap()
                .u32(1)
                .unwrap();
        }
        e.u32(6).unwrap().tag(Tag::new(304)).unwrap();
        e.map(3).unwrap().u32(1).unwrap().array(6).unwrap();
        for index in [purpose, coin, account] {
            e.u32(index).unwrap().bool(true).unwrap();
        }
        e.u32(2)
            .unwrap()
            .u32(u32::from_be_bytes(fingerprint.to_bytes()))
            .unwrap();
        e.u32(3).unwrap().u32(3).unwrap();
        e.u32(8)
            .unwrap()
            .u32(u32::from_be_bytes(xpub.parent_fingerprint.to_bytes()))
            .unwrap();
        (e.into_writer(), xpub, fingerprint)
    }

    fn variant_strategy() -> impl Strategy<Value = JadeAddressVariant> {
        prop_oneof![
            Just(JadeAddressVariant::Pkh),
            Just(JadeAddressVariant::ShWpkh),
            Just(JadeAddressVariant::Wpkh),
            Just(JadeAddressVariant::Tr),
        ]
    }

    proptest! {
        #[test]
        fn round_trips_any_single_sig_account(
            variant in variant_strategy(),
            seed in proptest::collection::vec(any::<u8>(), 16..64),
            account in 0u32..1000,
            testnet in any::<bool>(),
        ) {
            let (cbor, xpub, fingerprint) = jade_encode(variant, &seed, account, testnet);
            let export = jade_parse_account_export(cbor).unwrap();
            prop_assert_eq!(export.master_fingerprint, fingerprint.to_string());
            prop_assert_eq!(export.account_index, account);
            prop_assert_eq!(export.accounts[0].variant, variant);
            prop_assert_eq!(&export.accounts[0].xpub, &xpub.to_string());
        }

        #[test]
        fn never_panics_on_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = jade_parse_account_export(bytes);
        }
    }
}
