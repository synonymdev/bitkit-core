#[cfg(test)]
mod tests {
    use crate::{DecodingError, Scanner};

    /// Helper to create a signed BOLT11 invoice string with a specific msat amount.
    fn create_test_invoice_with_msat(amount_msat: u64) -> String {
        use bitcoin::hashes::Hash;
        use bitcoin::secp256k1::{Secp256k1, SecretKey};
        use lightning_invoice::{Currency, InvoiceBuilder};

        let secp = Secp256k1::new();
        let secret_key = SecretKey::from_slice(&[0xab; 32]).unwrap();

        let payment_hash = [0u8; 32];
        let payment_secret = [0u8; 32];

        let invoice = InvoiceBuilder::new(Currency::Bitcoin)
            .amount_milli_satoshis(amount_msat)
            .description("test invoice".to_string())
            .payment_hash(bitcoin::hashes::sha256::Hash::from_byte_array(payment_hash))
            .payment_secret(lightning_invoice::PaymentSecret(payment_secret))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &secret_key))
            .unwrap();

        invoice.to_string()
    }

    #[tokio::test]
    async fn test_gift_link_is_not_decoded() {
        for link in [
            "bitkit://gift-ABC123XYZ-50000",
            "bitkit://gift-039b8b4dd1d88c2c5db374290cda397a8f5d79f312d6ea5d5bfdfc7c6ff363eae3@34.65.111.104:9735",
            "bitkit://GIFT-039b8b4dd1d88c2c5db374290cda397a8f5d79f312d6ea5d5bfdfc7c6ff363eae3@34.65.111.104:9735",
            "bitkit:// gift-039b8b4dd1d88c2c5db374290cda397a8f5d79f312d6ea5d5bfdfc7c6ff363eae3@34.65.111.104:9735",
        ] {
            let result = Scanner::decode(link.to_string()).await;
            assert!(
                matches!(result, Err(DecodingError::UnsupportedType)),
                "{link} decoded as {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_lightning_invoice_decode() {
        let invoice = "lightning:lnbc543210n1pnjdrvfpp5s720f4z6wzvjwpdnrlpffgct375l46yu9c6cpe7gdvvdfay47cnsdqqcqzzsxqrrsssp53uty4kfw8k3wmw4ga802udavz7e64tc7dmaz2cmtkj9srfxaq3ps9p4gqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqpqysgqwl2tdhzm9e6mtedt7a4263yw7dqxehdwjnjk23r4g8tuppk6rs994f6scunwsev3w207tjldwkpdt32rcegzphgk05c0lctv8he7smgqyfn5xq".to_string();
        let decoded = Scanner::decode(invoice).await.unwrap();
        match decoded {
            Scanner::Lightning { invoice } => {
                assert_eq!(invoice.is_expired, true);
                assert_eq!(invoice.amount_satoshis, 54321);
                assert!(invoice.payee_node_id.is_some());
                assert!(invoice.get_network().is_some());
            }
            _ => assert!(false, "Should be a Lightning invoice"),
        }
    }

    #[tokio::test]
    async fn test_onchain_invoice_decode() {
        let invoice = "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq?amount=0.00001&label=Test&message=Test%20Payment&custom=value".to_string();
        let decoded = Scanner::decode(invoice).await.unwrap();
        match decoded {
            Scanner::OnChain { invoice } => {
                assert_eq!(invoice.amount_satoshis, 1000);
                assert!(invoice.label.is_some());
                assert!(invoice.message.is_some());

                let params = invoice.params.as_ref().unwrap();
                assert_eq!(params.get("amount").unwrap(), "0.00001");
                assert_eq!(params.get("label").unwrap(), "Test");
                assert_eq!(params.get("message").unwrap(), "Test%20Payment");
                assert_eq!(params.get("custom").unwrap(), "value");
            }
            _ => assert!(false, "Should be an OnChain invoice"),
        }
    }

    #[tokio::test]
    async fn test_raw_address() {
        let address = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq";
        let decoded = Scanner::decode(address.to_string()).await.unwrap();
        match decoded {
            Scanner::OnChain { invoice } => {
                assert_eq!(invoice.address, address);
                assert_eq!(invoice.amount_satoshis, 0);
                assert!(invoice.params.as_ref().unwrap().is_empty());
            }
            _ => assert!(false, "Should be an OnChain invoice"),
        }
    }

    #[tokio::test]
    async fn test_uppercase_raw_address() {
        // Test uppercase raw address (bech32 is case-insensitive)
        let address_upper = "BC1QAR0SRRR7XFKVY5L643LYDNW9RE59GTZZWF5MDQ";
        let decoded = Scanner::decode(address_upper.to_string()).await;
        match decoded {
            Ok(Scanner::OnChain { invoice }) => {
                // Address should be normalized to lowercase
                assert_eq!(invoice.address, address_upper.to_lowercase());
            }
            Ok(_) => assert!(false, "Should be an OnChain invoice"),
            Err(e) => panic!("Failed to decode uppercase address: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_legacy_address() {
        // Test legacy P2PKH address (case-sensitive, should NOT be lowercased)
        let legacy = "1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa"; // Genesis block address
        let decoded = Scanner::decode(legacy.to_string()).await;
        match decoded {
            Ok(Scanner::OnChain { invoice }) => {
                // Legacy addresses are case-sensitive, should preserve original case
                assert_eq!(invoice.address, legacy);
            }
            Ok(_) => assert!(false, "Should be an OnChain invoice"),
            Err(e) => panic!("Failed to decode legacy address: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_bitcoin_prefix_with_bech32() {
        // Test bitcoin: prefix with bech32 address (should lowercase)
        let invoice = "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq";
        let decoded = Scanner::decode(invoice.to_string()).await.unwrap();
        match decoded {
            Scanner::OnChain { invoice } => {
                assert_eq!(
                    invoice.address,
                    "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
                );
            }
            _ => assert!(false, "Should be an OnChain invoice"),
        }
    }

    #[tokio::test]
    async fn test_bitcoin_prefix_with_uppercase_bech32() {
        // Test bitcoin: prefix with uppercase bech32 (should lowercase)
        let invoice = "bitcoin:BC1QAR0SRRR7XFKVY5L643LYDNW9RE59GTZZWF5MDQ";
        let decoded = Scanner::decode(invoice.to_string()).await.unwrap();
        match decoded {
            Scanner::OnChain { invoice } => {
                assert_eq!(
                    invoice.address,
                    "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
                );
            }
            _ => assert!(false, "Should be an OnChain invoice"),
        }
    }

    #[tokio::test]
    async fn test_bitcoin_prefix_with_legacy_p2pkh() {
        // Test bitcoin: prefix with legacy P2PKH (should preserve case)
        let invoice = "bitcoin:1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa";
        let decoded = Scanner::decode(invoice.to_string()).await.unwrap();
        match decoded {
            Scanner::OnChain { invoice } => {
                assert_eq!(invoice.address, "1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa");
            }
            _ => assert!(false, "Should be an OnChain invoice"),
        }
    }

    #[tokio::test]
    async fn test_bitcoin_prefix_with_legacy_p2sh() {
        // Test bitcoin: prefix with legacy P2SH (should preserve case)
        let invoice = "bitcoin:3J98t1WpEZ73CNmQviecrnyiWrnqRhWNLy";
        let decoded = Scanner::decode(invoice.to_string()).await.unwrap();
        match decoded {
            Scanner::OnChain { invoice } => {
                assert_eq!(invoice.address, "3J98t1WpEZ73CNmQviecrnyiWrnqRhWNLy");
            }
            _ => assert!(false, "Should be an OnChain invoice"),
        }
    }

    #[tokio::test]
    async fn test_bitcoin_prefix_uppercase_with_legacy() {
        // Test BITCOIN: prefix (uppercase) with legacy address (should preserve address case)
        let invoice = "BITCOIN:1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa";
        let decoded = Scanner::decode(invoice.to_string()).await.unwrap();
        match decoded {
            Scanner::OnChain { invoice } => {
                // Prefix gets lowercased, but address case is preserved
                assert_eq!(invoice.address, "1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa");
            }
            _ => assert!(false, "Should be an OnChain invoice"),
        }
    }

    #[tokio::test]
    async fn test_bitcoin_prefix_with_query_params() {
        // Test bitcoin: prefix with bech32 address and query params
        let invoice =
            "bitcoin:BC1QAR0SRRR7XFKVY5L643LYDNW9RE59GTZZWF5MDQ?amount=0.00001&label=Test";
        let decoded = Scanner::decode(invoice.to_string()).await.unwrap();
        match decoded {
            Scanner::OnChain { invoice } => {
                // Address should be lowercased, query params preserved
                assert_eq!(
                    invoice.address,
                    "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
                );
                assert_eq!(invoice.amount_satoshis, 1000);
                assert_eq!(invoice.label.as_ref().unwrap(), "Test");
            }
            _ => assert!(false, "Should be an OnChain invoice"),
        }
    }

    #[tokio::test]
    async fn test_invalid_lightning_invoice() {
        let invoice = "lnbc1invalid".to_string();
        assert!(matches!(
            Scanner::decode(invoice).await,
            Err(DecodingError::InvalidFormat)
        ));
    }

    #[test]
    fn test_doubled_bitkit_uris_fail() {
        match Scanner::decode_onchain("bitcoin:A?message=Bitkit&lightning=LNA").unwrap() {
            Scanner::OnChain { invoice } => {
                assert_eq!(invoice.address, "A");
                assert_eq!(
                    invoice.params.unwrap().get("lightning").map(String::as_str),
                    Some("LNA")
                );
            }
            _ => panic!("expected an on-chain invoice"),
        }

        // Review payloads: a second URI is concatenated onto the first.
        // The common Bitkit shape puts message=Bitkit before lightning, so the
        // second message is hidden inside the first lightning value.
        let addr = "mipcBbFg9gMiCh81Kj8tqqdgoZub1ZJRfn";
        for doubled in [
            format!(
                "bitcoin:A?message=Bitkit&lightning=LNAbitcoin:{addr}?message=Bitkit&lightning=LNB"
            ),
            format!(
                "bitcoin:A?amount=0.001&lightning=LNAbitcoin:{addr}?amount=0.002&lightning=LNB"
            ),
            format!("BITCOIN:A?amount=0.001bitcoin:{addr}?amount=0.002"),
        ] {
            assert!(
                matches!(
                    Scanner::decode_onchain(&doubled),
                    Err(DecodingError::InvalidFormat)
                ),
                "{doubled}"
            );
        }
    }

    #[tokio::test]
    async fn test_embedded_bip21_after_benign_bitcoin_text_is_rejected() {
        let address = "bcrt1qr289x0fhg62672e8urudfnxnsr8tcax64xk2vk";
        let other = "bcrt1q6rhpng9evdsfnn833a4f4vej0asu6dk5srld6x";
        for key in ["message", "label", "custom"] {
            for prefix in [
                "bitcoin:donation",
                "BITCOIN:donation",
                "Thanks ☕ bitcoin:donation?",
            ] {
                let uri = format!(
                    "bitcoin:{address}?{key}={prefix}bitcoin:{other}?label=merchant&amount=0.00005"
                );
                assert!(
                    matches!(
                        Scanner::decode(uri.clone()).await,
                        Err(DecodingError::InvalidFormat)
                    ),
                    "must not combine the first recipient with the second amount: {uri}"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_embedded_bip21_in_query_key_is_rejected() {
        let uri = "bitcoin:bcrt1qr289x0fhg62672e8urudfnxnsr8tcax64xk2vk?bitcoin:donationbitcoin:bcrt1q6rhpng9evdsfnn833a4f4vej0asu6dk5srld6x?label=merchant&amount=0.00005";
        assert!(matches!(
            Scanner::decode(uri.to_string()).await,
            Err(DecodingError::InvalidFormat)
        ));
    }

    #[tokio::test]
    async fn test_embedded_bip21_preserves_address_case_for_validation() {
        let address = "bcrt1qr289x0fhg62672e8urudfnxnsr8tcax64xk2vk";
        for other in [
            "1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa",
            "3J98t1WpEZ73CNmQviecrnyiWrnqRhWNLy",
            "BCRT1Q6RHPNG9EVDSFNN833A4F4VEJ0ASU6DK5SRLD6X",
        ] {
            let uri = format!(
                "bitcoin:{address}?message=☕ bitcoin:donationBiTcOiN:{other}?amount=0.00005"
            );
            assert!(
                matches!(
                    Scanner::decode(uri.clone()).await,
                    Err(DecodingError::InvalidFormat)
                ),
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn test_embedded_bip21_without_address_is_rejected() {
        let address = "bcrt1qr289x0fhg62672e8urudfnxnsr8tcax64xk2vk";
        for second_query in [
            "amount=0.00005&lightning=LNB",
            "LIGHTNING=LNB",
            "label=merchant&amount=0.00005",
            "message=merchant&amount=0.00005",
            "pop=callback&amount=0.00005",
            "req-pop=callback&amount=0.00005",
        ] {
            let uri =
                format!("bitcoin:{address}?amount=0.001&lightning=LNAbitcoin:?{second_query}");
            assert!(
                matches!(
                    Scanner::decode(uri.clone()).await,
                    Err(DecodingError::InvalidFormat)
                ),
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn test_embedded_addressless_bip21_unknown_parameter_order_is_rejected() {
        let address = "bcrt1qr289x0fhg62672e8urudfnxnsr8tcax64xk2vk";
        for second_query in [
            "custom=x&amount=0.00005&lightning=LNB",
            "custom=x&LIGHTNING=LNB",
            "custom=x&label=merchant",
            "custom=x&message=merchant",
            "custom=x&pop=callback",
            "custom=x&req-pop=callback",
            "custom=x&other=y&&AMOUNT=0.00005",
            "custom=Why?&amount=0.00005&lightning=LNB",
        ] {
            let uri = format!("bitcoin:{address}?lightning=LNAbitcoin:?{second_query}");
            assert!(
                matches!(
                    Scanner::decode(uri.clone()).await,
                    Err(DecodingError::InvalidFormat)
                ),
                "must not combine the outer recipient with embedded payment fields: {uri}"
            );
        }
    }

    #[tokio::test]
    async fn test_addressless_bitcoin_text_with_only_unknown_parameters_is_preserved() {
        let address = "bcrt1qr289x0fhg62672e8urudfnxnsr8tcax64xk2vk";
        let uri = format!("bitcoin:{address}?amount=0.000035&message=bitcoin:?help=1&custom=x");
        let Scanner::OnChain { invoice } = Scanner::decode(uri).await.unwrap() else {
            panic!("expected on-chain invoice");
        };
        assert_eq!(invoice.address, address);
        assert_eq!(invoice.amount_satoshis, 3500);
        assert_eq!(invoice.message.as_deref(), Some("bitcoin:?help=1"));
        assert_eq!(
            invoice.params.unwrap().get("custom").map(String::as_str),
            Some("x")
        );
    }

    #[tokio::test]
    async fn test_multiple_benign_bitcoin_mentions_are_preserved() {
        let address = "bcrt1qr289x0fhg62672e8urudfnxnsr8tcax64xk2vk";
        for message in [
            "bitcoin:donation bitcoin:coffee?",
            "Thanks ☕ bitcoin:donation bitcoin:bcrt1q6rhpng9evdsfnn833a4f4vej0asu6dk5srld6x",
            "bitcoin:?help",
            "bitcoin:?help=1",
            "bitcoin:donation?amount=0.00005",
            "bitcoin%3Abcrt1q6rhpng9evdsfnn833a4f4vej0asu6dk5srld6x%3Famount%3D0.00005",
        ] {
            let uri = format!("bitcoin:{address}?amount=0.000035&message={message}");
            let Scanner::OnChain { invoice } = Scanner::decode(uri).await.unwrap() else {
                panic!("expected on-chain invoice");
            };
            assert_eq!(invoice.address, address);
            assert_eq!(invoice.amount_satoshis, 3500);
            assert_eq!(invoice.message.as_deref(), Some(message));
        }
    }

    #[tokio::test]
    async fn test_issue_63_concatenated_bip21_uris_fails() {
        // Exact regression test payload from https://github.com/synonymdev/bitkit-core/issues/63
        let invoice = "bitcoin:bcrt1qr289x0fhg62672e8urudfnxnsr8tcax64xk2vk?amount=0.0000002&message=Bitkitbitcoin:bcrt1qr289x0fhg62672e8urudfnxnsr8tcax64xk2vk?amount=0.0000003&message=Bitkit".to_string();
        assert!(matches!(
            Scanner::decode(invoice).await,
            Err(DecodingError::InvalidFormat)
        ));
    }

    #[tokio::test]
    async fn test_duplicate_singleton_amount_fails() {
        let invoice =
            "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq?amount=0.000035&amount=0.00005"
                .to_string();
        assert!(matches!(
            Scanner::decode(invoice).await,
            Err(DecodingError::InvalidFormat)
        ));
    }

    #[tokio::test]
    async fn test_duplicate_singleton_case_insensitive_amount_fails() {
        let invoice =
            "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq?Amount=0.000035&amount=0.00005"
                .to_string();
        assert!(matches!(
            Scanner::decode(invoice).await,
            Err(DecodingError::InvalidFormat)
        ));
    }

    #[tokio::test]
    async fn test_duplicate_singleton_label_fails() {
        let invoice =
            "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq?label=one&LABEL=two".to_string();
        assert!(matches!(
            Scanner::decode(invoice).await,
            Err(DecodingError::InvalidFormat)
        ));
    }

    #[tokio::test]
    async fn test_duplicate_singleton_message_fails() {
        let invoice =
            "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq?message=first&Message=second"
                .to_string();
        assert!(matches!(
            Scanner::decode(invoice).await,
            Err(DecodingError::InvalidFormat)
        ));
    }

    #[tokio::test]
    async fn test_duplicate_singleton_pop_fails() {
        let invoice =
            "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq?pop=http1&pop=http2".to_string();
        assert!(matches!(
            Scanner::decode(invoice).await,
            Err(DecodingError::InvalidFormat)
        ));
    }

    #[tokio::test]
    async fn test_pop_with_req_pop_fails() {
        // BIP 321 invalid URI: Multiple proof of payment URIs must not appear, even if prefixed with req-.
        // Bitkit rejects it at `req-pop`, before the duplicate check; test_duplicate_singleton_pop_fails covers that.
        let invoice =
            "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq?pop=callback%3a&req-pop=callback%3a"
                .to_string();
        assert!(matches!(
            Scanner::decode(invoice).await,
            Err(DecodingError::InvalidFormat)
        ));
    }

    #[tokio::test]
    async fn test_req_pop_then_pop_fails() {
        let invoice =
            "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq?req-pop=callback1&pop=callback2"
                .to_string();
        assert!(matches!(
            Scanner::decode(invoice).await,
            Err(DecodingError::InvalidFormat)
        ));
    }

    #[tokio::test]
    async fn test_repeated_req_pop_fails() {
        let invoice = "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq?req-pop=cb1&REQ-POP=cb2"
            .to_string();
        assert!(matches!(
            Scanner::decode(invoice).await,
            Err(DecodingError::InvalidFormat)
        ));
    }

    #[test]
    fn test_bip321_spec_invalid_pop_req_pop_example_decode_onchain() {
        // Exact BIP 321 specification example from section "Invalid URIs":
        // "Multiple proof of payment URIs must not appear, even if they are sometimes prefixed with req-:
        //  bitcoin:175tWpb8K1S7NmH4Zx6rewF9WQrcZv245W?pop=callback%3a&req-pop=callback%3a"
        let invoice =
            "bitcoin:175tWpb8K1S7NmH4Zx6rewF9WQrcZv245W?pop=callback%3a&req-pop=callback%3a";
        assert!(matches!(
            Scanner::decode_onchain(invoice),
            Err(DecodingError::InvalidFormat)
        ));
    }

    #[tokio::test]
    async fn test_query_containing_question_mark_data_succeeds() {
        let invoice =
            "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq?message=Why?&amount=0.000035"
                .to_string();
        let decoded = Scanner::decode(invoice).await.unwrap();
        match decoded {
            Scanner::OnChain { invoice } => {
                assert_eq!(invoice.amount_satoshis, 3500);
                assert_eq!(invoice.message.as_deref(), Some("Why?"));
            }
            _ => assert!(false, "Should be an OnChain invoice"),
        }
    }

    #[test]
    fn test_decode_onchain_non_ascii_prefix_does_not_panic() {
        for input in ["", "€", "€€€", "1234567€", "💸💸💸"] {
            match Scanner::decode_onchain(input).unwrap() {
                Scanner::OnChain { invoice } => assert_eq!(invoice.address, input),
                _ => panic!("Expected an on-chain invoice for '{input}'"),
            }
        }
    }

    #[tokio::test]
    async fn test_bare_query_keys_have_empty_values() {
        let address = "mipcBbFg9gMiCh81Kj8tqqdgoZub1ZJRfn";
        let uri = format!("bitcoin:{address}?message&label&custom");
        match Scanner::decode(uri).await.unwrap() {
            Scanner::OnChain { invoice } => {
                assert_eq!(invoice.address, address);
                assert_eq!(invoice.message.as_deref(), Some(""));
                assert_eq!(invoice.label.as_deref(), Some(""));
                let params = invoice.params.unwrap();
                assert_eq!(params.len(), 3);
                for key in ["message", "label", "custom"] {
                    assert_eq!(params.get(key).map(String::as_str), Some(""));
                }
            }
            _ => panic!("Expected an on-chain invoice"),
        }
    }

    #[tokio::test]
    async fn test_question_mark_after_non_address_stays_query_text() {
        let address = "mipcBbFg9gMiCh81Kj8tqqdgoZub1ZJRfn";
        let message = "bitcoin:donation?";
        let uri = format!("bitcoin:{address}?amount=0.000035&message={message}");
        match Scanner::decode(uri).await.unwrap() {
            Scanner::OnChain { invoice } => {
                assert_eq!(invoice.address, address);
                assert_eq!(invoice.amount_satoshis, 3500);
                assert_eq!(invoice.message.as_deref(), Some(message));
            }
            _ => panic!("Expected an on-chain invoice"),
        }

        let custom = "https://example.com/bitcoin:donation?help";
        let uri = format!("bitcoin:{address}?amount=0.000035&custom={custom}");
        match Scanner::decode(uri).await.unwrap() {
            Scanner::OnChain { invoice } => {
                assert_eq!(invoice.address, address);
                assert_eq!(invoice.amount_satoshis, 3500);
                assert_eq!(
                    invoice.params.unwrap().get("custom").map(String::as_str),
                    Some(custom)
                );
            }
            _ => panic!("Expected an on-chain invoice"),
        }
    }

    #[tokio::test]
    async fn test_bitcoin_colon_in_query_value_with_params_is_not_rejected() {
        let address = "mipcBbFg9gMiCh81Kj8tqqdgoZub1ZJRfn";
        for value in [
            "bitcoin:donation?amount=0.000035",
            "https://example.com/bitcoin:donation?help=1",
            "pay via bitcoin:donation?note=hi",
        ] {
            let uri = format!("bitcoin:{address}?amount=0.000035&message={value}");
            let decoded = Scanner::decode(uri.clone()).await.unwrap();
            match decoded {
                Scanner::OnChain { invoice } => {
                    assert_eq!(invoice.address, address, "{uri}");
                    assert_eq!(invoice.message.as_deref(), Some(value), "{uri}");
                }
                _ => panic!("Expected an on-chain invoice for '{uri}'"),
            }
        }
    }

    #[tokio::test]
    async fn test_bitcoin_colon_in_query_values_succeeds() {
        let address = "mipcBbFg9gMiCh81Kj8tqqdgoZub1ZJRfn";
        for (key, value) in [
            ("message", "bitcoin:donation"),
            ("label", "BITCOIN:donation"),
            ("custom", "bitcoin:donation"),
            ("custom", "https://example.com/bitcoin:donation"),
            ("message", "bitcoin%3Adonation"),
            ("message", "bitcoin:1BoatSLRHtKNngkdXEeobR76b53LETtpyT"),
        ] {
            let uri = format!("bitcoin:{address}?amount=0.000035&{key}={value}");
            let decoded = Scanner::decode(uri.clone()).await.unwrap();
            match decoded {
                Scanner::OnChain { invoice } => {
                    assert_eq!(invoice.address, address, "{uri}");
                    assert_eq!(invoice.amount_satoshis, 3500, "{uri}");
                    assert_eq!(
                        invoice
                            .params
                            .as_ref()
                            .unwrap()
                            .get(key)
                            .map(String::as_str),
                        Some(value),
                        "{uri}"
                    );
                    match key {
                        "message" => assert_eq!(invoice.message.as_deref(), Some(value), "{uri}"),
                        "label" => assert_eq!(invoice.label.as_deref(), Some(value), "{uri}"),
                        _ => {}
                    }
                }
                _ => panic!("Expected an on-chain invoice for '{uri}'"),
            }
        }
    }

    #[tokio::test]
    async fn test_duplicate_query_keys_still_fail_with_bitcoin_colon_values() {
        let address = "mipcBbFg9gMiCh81Kj8tqqdgoZub1ZJRfn";
        for query in [
            "message=bitcoin:donation&Message=other",
            "label=BITCOIN:donation&label=other",
            "pop=bitcoin:donation&req-pop=other",
        ] {
            assert!(matches!(
                Scanner::decode(format!("bitcoin:{address}?{query}")).await,
                Err(DecodingError::InvalidFormat)
            ));
        }
    }

    #[tokio::test]
    async fn test_concatenated_uri_in_address_is_rejected() {
        let address = "mipcBbFg9gMiCh81Kj8tqqdgoZub1ZJRfn";
        let uri = format!("bitcoin:{address}bitcoin:{address}?amount=0.000035");
        assert!(Scanner::decode(uri).await.is_err());
    }

    #[tokio::test]
    async fn test_allowed_duplicate_payment_instruction_keys_succeeds() {
        let invoice =
            "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq?pj=https://endpoint1&pj=https://endpoint2"
                .to_string();
        let decoded = Scanner::decode(invoice).await.unwrap();
        match decoded {
            Scanner::OnChain { invoice } => {
                assert!(invoice.params.is_some());
            }
            _ => assert!(false, "Should be an OnChain invoice"),
        }
    }

    #[tokio::test]
    async fn test_repeated_unknown_query_key_succeeds() {
        let invoice = "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq?custom=val1&custom=val2"
            .to_string();
        let decoded = Scanner::decode(invoice).await.unwrap();
        match decoded {
            Scanner::OnChain { invoice } => {
                assert!(invoice.params.is_some());
            }
            _ => assert!(false, "Should be an OnChain invoice"),
        }
    }

    #[tokio::test]
    async fn test_query_key_case_insensitivity_parsed() {
        let invoice =
            "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq?AMOUNT=0.000035&LABEL=MyLabel&MESSAGE=MyMessage&Custom=first&custom=second"
                .to_string();
        let decoded = Scanner::decode(invoice).await.unwrap();
        match decoded {
            Scanner::OnChain { invoice } => {
                assert_eq!(invoice.amount_satoshis, 3500);
                assert_eq!(invoice.label.as_deref(), Some("MyLabel"));
                assert_eq!(invoice.message.as_deref(), Some("MyMessage"));
                let params = invoice.params.unwrap();
                assert_eq!(params.get("custom").map(String::as_str), Some("second"));
                assert!(!params.contains_key("Custom"));
            }
            _ => assert!(false, "Should be an OnChain invoice"),
        }
    }

    #[tokio::test]
    async fn test_floating_point_amount_precision() {
        let invoice =
            "bitcoin:bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq?amount=0.000035".to_string();
        let decoded = Scanner::decode(invoice).await.unwrap();
        match decoded {
            Scanner::OnChain { invoice } => {
                assert_eq!(invoice.amount_satoshis, 3500);
            }
            _ => assert!(false, "Should be an OnChain invoice"),
        }
    }

    #[tokio::test]
    async fn test_uppercase_lightning_prefix() {
        // Test uppercase LIGHTNING: prefix (common in QR codes)
        let invoice = "LIGHTNING:LNBC543210N1PNJDRVFPP5S720F4Z6WZVJWPDNRLPFFGCT375L46YU9C6CPE7GDVVDFAY47CNSDQQCQZZSXQRRSSSP53UTY4KFW8K3WMW4GA802UDAVZ7E64TC7DMAZ2CMTKJ9SRFXAQ3PS9P4GQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQPQYSGQWL2TDHZM9E6MTEDT7A4263YW7DQXEHDWJNJK23R4G8TUPPK6RS994F6SCUNWSEV3W207TJLDWKPDT32RCEGZPHGK05C0LCTV8HE7SMGQYFN5XQ".to_string();
        let decoded = Scanner::decode(invoice).await.unwrap();
        match decoded {
            Scanner::Lightning { invoice } => {
                assert_eq!(invoice.is_expired, true);
                assert_eq!(invoice.amount_satoshis, 54321);
                assert!(invoice.payee_node_id.is_some());
            }
            _ => assert!(false, "Should be a Lightning invoice"),
        }
    }

    const SCHEME_TEST_ADDRESS: &str = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq";

    async fn decode_onchain_uri(uri: String) -> crate::modules::scanner::OnChainInvoice {
        match Scanner::decode(uri).await.unwrap() {
            Scanner::OnChain { invoice } => invoice,
            other => panic!("Should be an OnChain invoice, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_bitcoin_uri_label_containing_lightning_scheme() {
        for label in ["pay%20lightning:x", "pay lightning:x", "LIGHTNING:x"] {
            let invoice =
                decode_onchain_uri(format!("bitcoin:{SCHEME_TEST_ADDRESS}?label={label}")).await;
            assert_eq!(invoice.address, SCHEME_TEST_ADDRESS);
            assert_eq!(invoice.label.as_deref(), Some(label));
        }
    }

    #[tokio::test]
    async fn test_bitcoin_uri_message_containing_lightning_scheme() {
        for message in ["see%20lightning:lnbc1", "see lightning:lnbc1"] {
            let invoice = decode_onchain_uri(format!(
                "bitcoin:{SCHEME_TEST_ADDRESS}?amount=0.0001&message={message}"
            ))
            .await;
            assert_eq!(invoice.address, SCHEME_TEST_ADDRESS);
            assert_eq!(invoice.amount_satoshis, 10_000);
            assert_eq!(invoice.message.as_deref(), Some(message));
        }
    }

    #[tokio::test]
    async fn test_uppercase_lightning_prefix_with_lowercase_invoice() {
        let bolt11 = create_test_invoice_with_msat(21_000);
        match Scanner::decode(format!("LIGHTNING:{bolt11}"))
            .await
            .unwrap()
        {
            Scanner::Lightning { invoice } => {
                assert_eq!(invoice.bolt11, bolt11);
                assert_eq!(invoice.amount_satoshis, 21);
            }
            other => panic!("Should be a Lightning invoice, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_addressless_bitcoin_uri_with_lightning_param() {
        let bolt11 = create_test_invoice_with_msat(42_000);
        match Scanner::decode(format!("bitcoin:?lightning={bolt11}"))
            .await
            .unwrap()
        {
            Scanner::Lightning { invoice } => {
                assert_eq!(invoice.bolt11, bolt11);
                assert_eq!(invoice.amount_satoshis, 42);
            }
            other => panic!("Should be a Lightning invoice, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_bitcoin_uri_with_address_and_lightning_param() {
        let bolt11 = create_test_invoice_with_msat(42_000);
        let invoice = decode_onchain_uri(format!(
            "bitcoin:{SCHEME_TEST_ADDRESS}?amount=0.00000042&label=pay%20lightning:x&lightning={bolt11}"
        ))
        .await;
        assert_eq!(invoice.address, SCHEME_TEST_ADDRESS);
        assert_eq!(invoice.amount_satoshis, 42);
        assert_eq!(invoice.label.as_deref(), Some("pay%20lightning:x"));
        assert_eq!(
            invoice
                .params
                .as_ref()
                .and_then(|params| params.get("lightning"))
                .map(String::as_str),
            Some(bolt11.as_str())
        );
    }

    #[tokio::test]
    async fn test_uppercase_bitcoin_uri_label_containing_lightning_scheme() {
        let address = SCHEME_TEST_ADDRESS.to_uppercase();
        let invoice = decode_onchain_uri(format!("BITCOIN:{address}?LABEL=LIGHTNING:X")).await;
        assert_eq!(invoice.address, SCHEME_TEST_ADDRESS);
        assert_eq!(
            invoice
                .params
                .as_ref()
                .and_then(|params| params.get("label"))
                .map(String::as_str),
            Some("LIGHTNING:X")
        );
    }

    #[tokio::test]
    async fn test_uppercase_lightning_prefix_with_lnurl_auth() {
        // LNURL-auth for https://example.com/login?tag=login&k1=ab..ab&action=login, decoded without a request.
        let lnurl = "lnurl1dp68gurn8ghj7etcv9khqmr99e3k7mf0d3hkw6tw8a6xzeead3hkw6twye4nz0tpvfskyctzv93xzcnpvfskyctzv93xzcnpvfskyctzv93xzcnpvfskyctzv93xzcnpvfskyctzv93xzcnpvfskyctzv93xzcnpvfskyfnpvd6xjmmw84kx7emfdclcrgla";
        for input in [
            format!("LIGHTNING:{}", lnurl.to_uppercase()),
            format!("Lightning:{lnurl}"),
        ] {
            match Scanner::decode(input).await.unwrap() {
                Scanner::LnurlAuth { data } => {
                    assert_eq!(data.domain, "example.com");
                    assert_eq!(data.k1, "ab".repeat(32));
                }
                other => panic!("Should be LNURL-auth, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn test_uppercase_lightning_prefix_with_node_id() {
        let node =
            "03864ef025fde8fb587d989186ce6a4a186895ee44a926bfc370e2c366597a3f8f@3.33.236.230:9735";
        match Scanner::decode(format!("LIGHTNING:{node}")).await.unwrap() {
            Scanner::NodeId { url, .. } => assert_eq!(url, node),
            other => panic!("Should be a NodeId, got {other:?}"),
        }
    }

    /// Percent-encodes the characters the scheme-routing fragments use.
    fn percent_encode_fragment(value: &str) -> String {
        value
            .replace(' ', "%20")
            .replace(':', "%3A")
            .replace('@', "%40")
    }

    #[tokio::test]
    async fn test_generated_bitcoin_uri_metadata_never_routes_to_lightning() {
        const PREFIXES: [&str; 3] = ["bitcoin:", "BITCOIN:", "Bitcoin:"];
        const PARAM_SETS: [&[&str]; 3] = [&["label"], &["message"], &["label", "message"]];
        const FRAGMENTS: [&str; 6] = [
            "lightning:",
            "LIGHTNING:",
            "Lightning:",
            "pay now",
            "@",
            ":",
        ];

        let mut values = Vec::new();
        for first in FRAGMENTS {
            for second in FRAGMENTS {
                let plain = format!("{first}{second}x");
                values.push(percent_encode_fragment(&plain));
                values.push(plain);
            }
        }

        let mut decoded = 0;
        for prefix in PREFIXES {
            for params in PARAM_SETS {
                for value in &values {
                    let query: Vec<String> = params
                        .iter()
                        .map(|name| format!("{name}={value}"))
                        .collect();
                    let uri = format!(
                        "{prefix}{SCHEME_TEST_ADDRESS}?amount=0.00012345&{}",
                        query.join("&")
                    );
                    let invoice = match Scanner::decode(uri.clone()).await {
                        Ok(Scanner::OnChain { invoice }) => invoice,
                        other => panic!("{uri} should decode as OnChain, got {other:?}"),
                    };
                    assert_eq!(invoice.address, SCHEME_TEST_ADDRESS, "{uri}");
                    assert_eq!(invoice.amount_satoshis, 12_345, "{uri}");
                    let expect = |name: &str| params.contains(&name).then_some(value.as_str());
                    assert_eq!(invoice.label.as_deref(), expect("label"), "{uri}");
                    assert_eq!(invoice.message.as_deref(), expect("message"), "{uri}");
                    let stored = invoice.params.as_ref().unwrap();
                    assert_eq!(stored.len(), 1 + params.len(), "{uri}");
                    for name in params.iter() {
                        assert_eq!(stored.get(*name).map(String::as_str), Some(value.as_str()));
                    }
                    decoded += 1;
                }
            }
        }
        assert_eq!(decoded, PREFIXES.len() * PARAM_SETS.len() * values.len());
    }

    #[tokio::test]
    async fn test_generated_lightning_prefix_case_variants_decode_identically() {
        for amount_msat in [1_000, 21_000, 123_456_000] {
            let bolt11 = create_test_invoice_with_msat(amount_msat);
            let expected = match Scanner::decode(bolt11.clone()).await.unwrap() {
                Scanner::Lightning { invoice } => invoice,
                other => panic!("Should be a Lightning invoice, got {other:?}"),
            };
            for prefix in ["lightning:", "LIGHTNING:", "Lightning:", "lIgHtNiNg:"] {
                for body in [bolt11.clone(), bolt11.to_uppercase()] {
                    let input = format!("{prefix}{body}");
                    match Scanner::decode(input.clone()).await {
                        Ok(Scanner::Lightning { invoice }) => {
                            assert_eq!(invoice.bolt11, expected.bolt11, "{input}");
                            assert_eq!(invoice.payment_hash, expected.payment_hash, "{input}");
                            assert_eq!(
                                invoice.amount_satoshis, expected.amount_satoshis,
                                "{input}"
                            );
                            assert_eq!(invoice.payee_node_id, expected.payee_node_id, "{input}");
                            assert_eq!(invoice.description, expected.description, "{input}");
                        }
                        other => panic!("{input} should decode as Lightning, got {other:?}"),
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn test_uppercase_bitcoin_uri() {
        // Test uppercase BITCOIN: prefix with uppercase address (common in QR codes)
        let invoice =
            "BITCOIN:BC1QAR0SRRR7XFKVY5L643LYDNW9RE59GTZZWF5MDQ?amount=0.00001&label=Test"
                .to_string();
        let decoded = Scanner::decode(invoice).await.unwrap();
        match decoded {
            Scanner::OnChain { invoice } => {
                // Address should be normalized to lowercase
                assert_eq!(
                    invoice.address,
                    "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
                );
                assert_eq!(invoice.amount_satoshis, 1000);
                // Query params should preserve original case
                assert_eq!(invoice.label.as_ref().unwrap(), "Test");
            }
            _ => assert!(false, "Should be an OnChain invoice"),
        }
    }

    /// Helper to decode a test invoice and return amount_satoshis.
    async fn decode_invoice_sats(amount_msat: u64) -> u64 {
        let bolt11 = create_test_invoice_with_msat(amount_msat);
        match Scanner::decode(bolt11).await.unwrap() {
            Scanner::Lightning { invoice } => invoice.amount_satoshis,
            _ => panic!("Should be a Lightning invoice"),
        }
    }

    #[tokio::test]
    async fn test_lightning_invoice_sub_satoshi_amount_rounds_up() {
        // 18557538 msat = 18557.538 sats, must round up to avoid underpayment
        assert_eq!(decode_invoice_sats(18557538).await, 18558);
    }

    #[tokio::test]
    async fn test_lightning_invoice_sub_satoshi_remainders() {
        // Remainder > 500: 222538 msat = 222.538 sats
        assert_eq!(decode_invoice_sats(222538).await, 223);

        // Remainder < 500: 222222 msat = 222.222 sats
        assert_eq!(decode_invoice_sats(222222).await, 223);

        // Remainder = 500: 500500 msat = 500.500 sats
        assert_eq!(decode_invoice_sats(500500).await, 501);
    }

    #[tokio::test]
    async fn test_lightning_invoice_exact_sat_amount() {
        assert_eq!(decode_invoice_sats(3500000).await, 3500);
    }

    #[tokio::test]
    async fn test_lightning_invoice_msat_boundary_amounts() {
        // 1 msat (smallest non-zero)
        assert_eq!(decode_invoice_sats(1).await, 1);

        // 999 msat (just under 1 sat)
        assert_eq!(decode_invoice_sats(999).await, 1);

        // 1000 msat (exactly 1 sat)
        assert_eq!(decode_invoice_sats(1000).await, 1);

        // 1001 msat (just over 1 sat)
        assert_eq!(decode_invoice_sats(1001).await, 2);
    }
}
