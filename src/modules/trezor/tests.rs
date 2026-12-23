//! Tests for the Trezor module.

#[cfg(test)]
mod tests {
    use crate::modules::trezor::{
        encode_callback_transport_error, TrezorCoinType, TrezorDeviceInfo, TrezorError,
        TrezorFeatures, TrezorScriptType, TrezorSignTxParams, TrezorSignedTx,
        TrezorTransportErrorCode, TrezorTransportType, TrezorTxInput, TrezorTxOutput,
    };

    // ========================================================================
    // Error Conversion Tests
    // ========================================================================

    #[test]
    fn test_error_conversion_device_not_found() {
        use trezor_connect_rs::error::TransportError;
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Transport(TransportError::DeviceNotFound);
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::DeviceNotFound));
    }

    #[test]
    fn test_error_conversion_device_disconnected() {
        use trezor_connect_rs::error::TransportError;
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Transport(TransportError::DeviceDisconnected);
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::DeviceDisconnected));
    }

    #[test]
    fn test_error_conversion_device_busy() {
        use trezor_connect_rs::error::TransportError;
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Transport(TransportError::DeviceBusy);
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::DeviceBusy));
    }

    #[test]
    fn test_callback_open_device_busy_maps_to_device_busy() {
        use trezor_connect_rs::error::TransportError;
        use trezor_connect_rs::TrezorError as TcError;

        let callback_error = encode_callback_transport_error(
            "native transport busy".to_string(),
            Some(TrezorTransportErrorCode::DeviceBusy),
        );
        let tc_err = TcError::Transport(TransportError::UnableToOpen(callback_error));
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::DeviceBusy));
    }

    #[test]
    fn test_callback_data_transfer_busy_maps_to_device_busy() {
        use trezor_connect_rs::error::TransportError;
        use trezor_connect_rs::TrezorError as TcError;

        let callback_error = encode_callback_transport_error(
            String::new(),
            Some(TrezorTransportErrorCode::DeviceBusy),
        );
        let tc_err = TcError::Transport(TransportError::DataTransfer(callback_error));
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::DeviceBusy));
    }

    #[test]
    fn test_error_conversion_timeout() {
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Timeout;
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::Timeout));
    }

    #[test]
    fn test_error_conversion_cancelled() {
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Cancelled;
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::UserCancelled));
    }

    #[test]
    fn test_error_conversion_pin_required() {
        use trezor_connect_rs::error::DeviceError;
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Device(DeviceError::PinRequired);
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::PinRequired));
    }

    #[test]
    fn test_error_conversion_invalid_pin() {
        use trezor_connect_rs::error::DeviceError;
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Device(DeviceError::InvalidPin);
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::InvalidPin));
    }

    #[test]
    fn test_error_conversion_pin_cancelled() {
        use trezor_connect_rs::error::DeviceError;
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Device(DeviceError::PinCancelled);
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::PinCancelled));
    }

    #[test]
    fn test_error_conversion_passphrase_required() {
        use trezor_connect_rs::error::DeviceError;
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Device(DeviceError::PassphraseRequired);
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::PassphraseRequired));
    }

    #[test]
    fn test_error_conversion_action_cancelled() {
        use trezor_connect_rs::error::DeviceError;
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Device(DeviceError::ActionCancelled);
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::UserCancelled));
    }

    #[test]
    fn test_error_conversion_not_connected() {
        use trezor_connect_rs::error::DeviceError;
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Device(DeviceError::NotConnected);
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::NotConnected));
    }

    // The following tests start from raw Trezor protocol `Failure` codes
    // (FailureType in proto/messages-common.proto) and assert they surface as
    // typed bitkit-core errors through the existing conversion path — i.e. a
    // wrong-PIN `Failure { code: 7 }` reaches the app as TrezorError::InvalidPin
    // rather than a generic device error.

    #[test]
    fn test_failure_code_pin_invalid_surfaces_as_invalid_pin() {
        use trezor_connect_rs::error::DeviceError;
        use trezor_connect_rs::TrezorError as TcError;

        // Failure_PinInvalid = 7
        let tc_err = TcError::Device(DeviceError::from_failure(
            Some(7),
            "invalid pin".to_string(),
        ));
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::InvalidPin));
    }

    #[test]
    fn test_failure_code_pin_cancelled_surfaces_as_pin_cancelled() {
        use trezor_connect_rs::error::DeviceError;
        use trezor_connect_rs::TrezorError as TcError;

        // Failure_PinCancelled = 6
        let tc_err = TcError::Device(DeviceError::from_failure(Some(6), "cancelled".to_string()));
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::PinCancelled));
    }

    #[test]
    fn test_failure_code_pin_expected_surfaces_as_pin_required() {
        use trezor_connect_rs::error::DeviceError;
        use trezor_connect_rs::TrezorError as TcError;

        // Failure_PinExpected = 5
        let tc_err = TcError::Device(DeviceError::from_failure(
            Some(5),
            "pin expected".to_string(),
        ));
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::PinRequired));
    }

    #[test]
    fn test_failure_code_action_cancelled_surfaces_as_user_cancelled() {
        use trezor_connect_rs::error::DeviceError;
        use trezor_connect_rs::TrezorError as TcError;

        // Failure_ActionCancelled = 4
        let tc_err = TcError::Device(DeviceError::from_failure(
            Some(4),
            "action cancelled".to_string(),
        ));
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::UserCancelled));
    }

    #[test]
    fn test_failure_code_unknown_stays_generic_device_error() {
        use trezor_connect_rs::error::DeviceError;
        use trezor_connect_rs::TrezorError as TcError;

        // Unknown code (Failure_FirmwareError = 99) must remain a generic device
        // error so existing behavior is preserved.
        let tc_err = TcError::Device(DeviceError::from_failure(Some(99), "boom".to_string()));
        let err: TrezorError = tc_err.into();

        match err {
            TrezorError::DeviceError { error_details } => {
                assert!(error_details.contains("99"));
                assert!(error_details.contains("boom"));
            }
            other => panic!("expected generic DeviceError, got {other:?}"),
        }
    }

    #[test]
    fn test_error_conversion_pairing_required() {
        use trezor_connect_rs::error::ThpError;
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Thp(ThpError::PairingRequired);
        let err: TrezorError = tc_err.into();

        assert!(matches!(err, TrezorError::PairingRequired));
    }

    #[test]
    fn test_error_conversion_pairing_failed() {
        use trezor_connect_rs::error::ThpError;
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Thp(ThpError::PairingFailed("code mismatch".to_string()));
        let err: TrezorError = tc_err.into();

        match err {
            TrezorError::PairingFailed { error_details } => {
                assert!(error_details.contains("code mismatch"));
            }
            _ => panic!("Expected PairingFailed error"),
        }
    }

    #[test]
    fn test_error_conversion_invalid_path() {
        use trezor_connect_rs::error::BitcoinError;
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Bitcoin(BitcoinError::InvalidPath("bad path format".to_string()));
        let err: TrezorError = tc_err.into();

        match err {
            TrezorError::InvalidPath { error_details } => {
                assert!(error_details.contains("bad path format"));
            }
            _ => panic!("Expected InvalidPath error"),
        }
    }

    #[test]
    fn test_error_conversion_protocol_error() {
        use trezor_connect_rs::error::ProtocolError;
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Protocol(ProtocolError::InvalidHeader);
        let err: TrezorError = tc_err.into();

        match err {
            TrezorError::ProtocolError { error_details } => {
                assert!(error_details.contains("Invalid header"));
            }
            _ => panic!("Expected ProtocolError"),
        }
    }

    #[test]
    fn test_error_conversion_session_expired() {
        use trezor_connect_rs::error::SessionError;
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::Session(SessionError::Expired);
        let err: TrezorError = tc_err.into();

        match err {
            TrezorError::SessionError { error_details } => {
                assert!(error_details.contains("expired"));
            }
            _ => panic!("Expected SessionError"),
        }
    }

    #[test]
    fn test_error_conversion_io_error() {
        use trezor_connect_rs::TrezorError as TcError;

        let tc_err = TcError::IoError("file not found".to_string());
        let err: TrezorError = tc_err.into();

        match err {
            TrezorError::IoError { error_details } => {
                assert!(error_details.contains("file not found"));
            }
            _ => panic!("Expected IoError"),
        }
    }

    // ========================================================================
    // Type Conversion Tests
    // ========================================================================

    #[test]
    fn test_script_type_conversion_spend_address() {
        let trezor_type = TrezorScriptType::SpendAddress;
        let tc_type: trezor_connect_rs::ScriptType = trezor_type.into();
        assert!(matches!(
            tc_type,
            trezor_connect_rs::ScriptType::SpendAddress
        ));
    }

    #[test]
    fn test_script_type_conversion_spend_p2sh_witness() {
        let trezor_type = TrezorScriptType::SpendP2shWitness;
        let tc_type: trezor_connect_rs::ScriptType = trezor_type.into();
        assert!(matches!(
            tc_type,
            trezor_connect_rs::ScriptType::SpendP2SHWitness
        ));
    }

    #[test]
    fn test_script_type_conversion_spend_witness() {
        let trezor_type = TrezorScriptType::SpendWitness;
        let tc_type: trezor_connect_rs::ScriptType = trezor_type.into();
        assert!(matches!(
            tc_type,
            trezor_connect_rs::ScriptType::SpendWitness
        ));
    }

    #[test]
    fn test_script_type_conversion_spend_taproot() {
        let trezor_type = TrezorScriptType::SpendTaproot;
        let tc_type: trezor_connect_rs::ScriptType = trezor_type.into();
        assert!(matches!(
            tc_type,
            trezor_connect_rs::ScriptType::SpendTaproot
        ));
    }

    #[test]
    fn test_script_type_conversion_external() {
        let trezor_type = TrezorScriptType::External;
        let tc_type: trezor_connect_rs::ScriptType = trezor_type.into();
        assert!(matches!(tc_type, trezor_connect_rs::ScriptType::External));
    }

    #[test]
    fn test_transport_type_from_trezor_connect() {
        use trezor_connect_rs::TransportType;

        let usb_type = TransportType::Usb;
        let result: TrezorTransportType = usb_type.into();
        assert!(matches!(result, TrezorTransportType::Usb));

        let bt_type = TransportType::Bluetooth;
        let result: TrezorTransportType = bt_type.into();
        assert!(matches!(result, TrezorTransportType::Bluetooth));
    }

    #[test]
    fn test_tx_input_conversion() {
        let input = TrezorTxInput {
            prev_hash: "abcd1234".to_string(),
            prev_index: 0,
            path: "m/84'/0'/0'/0/0".to_string(),
            amount: 100000,
            script_type: TrezorScriptType::SpendWitness,
            sequence: Some(0xFFFFFFFD),
            orig_hash: None,
            orig_index: None,
        };

        let tc_input: trezor_connect_rs::SignTxInput = input.into();

        assert_eq!(tc_input.prev_hash, "abcd1234");
        assert_eq!(tc_input.prev_index, 0);
        assert_eq!(tc_input.path, "m/84'/0'/0'/0/0");
        assert_eq!(tc_input.amount, 100000);
        assert!(matches!(
            tc_input.script_type,
            trezor_connect_rs::ScriptType::SpendWitness
        ));
        assert_eq!(tc_input.sequence, Some(0xFFFFFFFD));
    }

    #[test]
    fn test_tx_output_external_conversion() {
        let output = TrezorTxOutput {
            address: Some("bc1qtest...".to_string()),
            path: None,
            amount: 90000,
            script_type: None,
            op_return_data: None,
            orig_hash: None,
            orig_index: None,
        };

        let tc_output: trezor_connect_rs::SignTxOutput = output.into();

        assert_eq!(tc_output.address, Some("bc1qtest...".to_string()));
        assert!(tc_output.path.is_none());
        assert_eq!(tc_output.amount, 90000);
    }

    #[test]
    fn test_tx_output_change_conversion() {
        let output = TrezorTxOutput {
            address: None,
            path: Some("m/84'/0'/0'/1/0".to_string()),
            amount: 5000,
            script_type: Some(TrezorScriptType::SpendWitness),
            op_return_data: None,
            orig_hash: None,
            orig_index: None,
        };

        let tc_output: trezor_connect_rs::SignTxOutput = output.into();

        assert!(tc_output.address.is_none());
        assert_eq!(tc_output.path, Some("m/84'/0'/0'/1/0".to_string()));
        assert_eq!(tc_output.amount, 5000);
        assert!(matches!(
            tc_output.script_type,
            Some(trezor_connect_rs::ScriptType::SpendWitness)
        ));
    }

    #[test]
    fn test_tx_output_op_return_conversion() {
        let output = TrezorTxOutput {
            address: None,
            path: None,
            amount: 0,
            script_type: None,
            op_return_data: Some("deadbeef".to_string()),
            orig_hash: None,
            orig_index: None,
        };

        let tc_output: trezor_connect_rs::SignTxOutput = output.into();

        assert!(tc_output.address.is_none());
        assert!(tc_output.path.is_none());
        assert_eq!(tc_output.amount, 0);
        assert_eq!(tc_output.op_return_data, Some("deadbeef".to_string()));
    }

    #[test]
    fn test_sign_tx_params_conversion() {
        let params = TrezorSignTxParams {
            inputs: vec![TrezorTxInput {
                prev_hash: "abcd".to_string(),
                prev_index: 0,
                path: "m/84'/0'/0'/0/0".to_string(),
                amount: 100000,
                script_type: TrezorScriptType::SpendWitness,
                sequence: None,
                orig_hash: None,
                orig_index: None,
            }],
            outputs: vec![TrezorTxOutput {
                address: Some("bc1q...".to_string()),
                path: None,
                amount: 90000,
                script_type: None,
                op_return_data: None,
                orig_hash: None,
                orig_index: None,
            }],
            coin: Some(TrezorCoinType::Bitcoin),
            lock_time: Some(0),
            version: Some(2),
            prev_txs: vec![],
        };

        let tc_params: trezor_connect_rs::SignTxParams = params.into();

        assert_eq!(tc_params.inputs.len(), 1);
        assert_eq!(tc_params.outputs.len(), 1);
        assert_eq!(tc_params.coin, Some(trezor_connect_rs::Network::Bitcoin));
        assert_eq!(tc_params.lock_time, Some(0));
        assert_eq!(tc_params.version, Some(2));
    }

    #[test]
    fn test_signed_tx_response_conversion() {
        let response = trezor_connect_rs::SignedTxResponse {
            signatures: vec!["sig1".to_string(), "sig2".to_string()],
            serialized_tx: "rawtx".to_string(),
            txid: None,
            witnesses: None,
        };

        let result: TrezorSignedTx = response.into();

        assert_eq!(result.signatures, vec!["sig1", "sig2"]);
        assert_eq!(result.serialized_tx, "rawtx");
        assert!(result.txid.is_none());
    }

    // ========================================================================
    // Device Info Conversion Tests
    // ========================================================================

    #[test]
    fn test_device_info_from_trezor_connect() {
        use trezor_connect_rs::{DeviceInfo, TransportType};

        let tc_info = DeviceInfo {
            id: "device123".to_string(),
            transport_type: TransportType::Usb,
            name: Some("Trezor Safe 5".to_string()),
            path: "/dev/trezor0".to_string(),
            label: Some("My Trezor".to_string()),
            model: Some("Safe 5".to_string()),
            is_bootloader: false,
        };

        let result: TrezorDeviceInfo = tc_info.into();

        assert_eq!(result.id, "device123");
        assert!(matches!(result.transport_type, TrezorTransportType::Usb));
        assert_eq!(result.name, Some("Trezor Safe 5".to_string()));
        assert_eq!(result.path, "/dev/trezor0");
        assert_eq!(result.label, Some("My Trezor".to_string()));
        assert_eq!(result.model, Some("Safe 5".to_string()));
        assert!(!result.is_bootloader);
    }

    #[test]
    fn test_features_from_trezor_connect() {
        use trezor_connect_rs::device::Features;

        let tc_features = Features {
            vendor: Some("trezor.io".to_string()),
            model: Some("Safe 5".to_string()),
            label: Some("My Wallet".to_string()),
            device_id: Some("ABC123".to_string()),
            major_version: Some(2),
            minor_version: Some(8),
            patch_version: Some(0),
            pin_protection: Some(true),
            unlocked: Some(true),
            passphrase_protection: Some(false),
            initialized: Some(true),
            needs_backup: Some(false),
            ..Default::default()
        };

        let result: TrezorFeatures = tc_features.into();

        assert_eq!(result.vendor, Some("trezor.io".to_string()));
        assert_eq!(result.model, Some("Safe 5".to_string()));
        assert_eq!(result.label, Some("My Wallet".to_string()));
        assert_eq!(result.device_id, Some("ABC123".to_string()));
        assert_eq!(result.major_version, Some(2));
        assert_eq!(result.minor_version, Some(8));
        assert_eq!(result.patch_version, Some(0));
        assert_eq!(result.pin_protection, Some(true));
        assert_eq!(result.unlocked, Some(true));
        assert_eq!(result.passphrase_protection, Some(false));
        assert_eq!(result.initialized, Some(true));
        assert_eq!(result.needs_backup, Some(false));
    }

    #[test]
    fn test_features_from_trezor_connect_maps_unlocked_false() {
        use trezor_connect_rs::device::Features;

        let tc_features = Features {
            pin_protection: Some(true),
            unlocked: Some(false),
            ..Default::default()
        };

        let result: TrezorFeatures = tc_features.into();

        assert_eq!(result.pin_protection, Some(true));
        assert_eq!(result.unlocked, Some(false));
    }

    #[test]
    fn test_features_from_trezor_connect_maps_unlocked_none() {
        use trezor_connect_rs::device::Features;

        let tc_features = Features {
            pin_protection: Some(true),
            unlocked: None,
            ..Default::default()
        };

        let result: TrezorFeatures = tc_features.into();

        assert_eq!(result.pin_protection, Some(true));
        assert_eq!(result.unlocked, None);
    }

    // ========================================================================
    // Path Validation Tests
    // ========================================================================

    #[test]
    fn test_valid_bip84_path() {
        use crate::modules::trezor::implementation::validate_derivation_path;

        assert!(validate_derivation_path("m/84'/0'/0'/0/0").is_ok());
        assert!(validate_derivation_path("m/84'/0'/0'/1/0").is_ok());
        assert!(validate_derivation_path("m/84'/0'/0'").is_ok());
    }

    #[test]
    fn test_valid_bip44_path() {
        use crate::modules::trezor::implementation::validate_derivation_path;

        assert!(validate_derivation_path("m/44'/0'/0'/0/0").is_ok());
        assert!(validate_derivation_path("m/44'/0'/0'/1/0").is_ok());
    }

    #[test]
    fn test_valid_bip49_path() {
        use crate::modules::trezor::implementation::validate_derivation_path;

        assert!(validate_derivation_path("m/49'/0'/0'/0/0").is_ok());
    }

    #[test]
    fn test_valid_bip86_path() {
        use crate::modules::trezor::implementation::validate_derivation_path;

        assert!(validate_derivation_path("m/86'/0'/0'/0/0").is_ok());
    }

    #[test]
    fn test_valid_bip84_path_h_notation() {
        use crate::modules::trezor::implementation::validate_derivation_path;

        assert!(validate_derivation_path("m/84h/0h/0h/0/0").is_ok());
        assert!(validate_derivation_path("m/84h/0h/0h/1/0").is_ok());
        assert!(validate_derivation_path("m/84h/0h/0h").is_ok());
    }

    #[test]
    fn test_invalid_path_missing_m() {
        use crate::modules::trezor::implementation::validate_derivation_path;

        let result = validate_derivation_path("84'/0'/0'/0/0");
        assert!(result.is_err());
        match result {
            Err(TrezorError::InvalidPath { error_details }) => {
                assert!(error_details.contains("must start with 'm/'"));
            }
            _ => panic!("Expected InvalidPath error"),
        }
    }

    #[test]
    fn test_invalid_path_empty_after_m() {
        use crate::modules::trezor::implementation::validate_derivation_path;

        let result = validate_derivation_path("m/");
        assert!(result.is_err());
        match result {
            Err(TrezorError::InvalidPath { error_details }) => {
                assert!(error_details.contains("cannot be empty"));
            }
            _ => panic!("Expected InvalidPath error"),
        }
    }

    #[test]
    fn test_invalid_path_non_numeric() {
        use crate::modules::trezor::implementation::validate_derivation_path;

        let result = validate_derivation_path("m/84'/abc/0'/0/0");
        assert!(result.is_err());
        match result {
            Err(TrezorError::InvalidPath { error_details }) => {
                assert!(error_details.contains("must be a number"));
            }
            _ => panic!("Expected InvalidPath error"),
        }
    }

    #[test]
    fn test_invalid_path_empty_component() {
        use crate::modules::trezor::implementation::validate_derivation_path;

        let result = validate_derivation_path("m/84'//0'/0/0");
        assert!(result.is_err());
        match result {
            Err(TrezorError::InvalidPath { error_details }) => {
                assert!(error_details.contains("Empty path component"));
            }
            _ => panic!("Expected InvalidPath error"),
        }
    }

    // ========================================================================
    // Error Display Tests
    // ========================================================================

    #[test]
    fn test_error_display_messages() {
        let err = TrezorError::DeviceNotFound;
        assert_eq!(err.to_string(), "No Trezor device found");

        let err = TrezorError::PinRequired;
        assert_eq!(err.to_string(), "PIN is required");

        let err = TrezorError::UserCancelled;
        assert_eq!(err.to_string(), "Action cancelled by user");

        let err = TrezorError::Timeout;
        assert_eq!(err.to_string(), "Operation timed out");

        let err = TrezorError::NotInitialized;
        assert_eq!(
            err.to_string(),
            "Trezor not initialized. Call trezor_initialize first."
        );

        let err = TrezorError::NotConnected;
        assert_eq!(
            err.to_string(),
            "No device connected. Call trezor_connect first."
        );
    }

    #[test]
    fn test_account_type_to_script_type() {
        use crate::modules::onchain::AccountType;
        use crate::modules::trezor::account_info::account_type_to_script_type;

        assert!(matches!(
            account_type_to_script_type(AccountType::Legacy),
            TrezorScriptType::SpendAddress
        ));
        assert!(matches!(
            account_type_to_script_type(AccountType::WrappedSegwit),
            TrezorScriptType::SpendP2shWitness
        ));
        assert!(matches!(
            account_type_to_script_type(AccountType::NativeSegwit),
            TrezorScriptType::SpendWitness
        ));
        assert!(matches!(
            account_type_to_script_type(AccountType::Taproot),
            TrezorScriptType::SpendTaproot
        ));
    }

    #[test]
    fn test_script_type_reverse_conversion() {
        use trezor_connect_rs::ScriptType;

        let cases = vec![
            (ScriptType::SpendAddress, TrezorScriptType::SpendAddress),
            (
                ScriptType::SpendP2SHWitness,
                TrezorScriptType::SpendP2shWitness,
            ),
            (ScriptType::SpendWitness, TrezorScriptType::SpendWitness),
            (ScriptType::SpendTaproot, TrezorScriptType::SpendTaproot),
            (ScriptType::SpendMultisig, TrezorScriptType::SpendMultisig),
            (ScriptType::External, TrezorScriptType::External),
        ];

        for (tc_type, expected) in cases {
            let result: TrezorScriptType = tc_type.into();
            assert_eq!(result, expected);
        }
    }

    // ========================================================================
    // UI Callback Adapter Tests
    // ========================================================================
    //
    // These tests lock down the bridge between bitkit-core's UniFFI-friendly
    // `TrezorUiCallback` and trezor-connect-rs's `TrezorUiCallback`. The
    // passphrase variants are variant-for-variant identical across the two
    // crates; the adapter just retypes them so UniFFI's foreign-callback
    // requirements (which trezor-connect-rs intentionally doesn't depend on)
    // can stay isolated to bitkit-core.

    use crate::modules::trezor::implementation::UiCallbackAdapter;
    use crate::modules::trezor::PassphraseResponse;
    use std::sync::{Arc, Mutex};
    use trezor_connect_rs::TrezorUiCallback as TcUiCallback;

    /// Test double that returns canned responses and records call args.
    struct MockUiCallback {
        pin_response: String,
        passphrase_response: Mutex<Option<PassphraseResponse>>,
        last_passphrase_on_device: Mutex<Option<bool>>,
    }

    impl MockUiCallback {
        fn new(pin: &str, passphrase: PassphraseResponse) -> Arc<Self> {
            Arc::new(Self {
                pin_response: pin.to_string(),
                passphrase_response: Mutex::new(Some(passphrase)),
                last_passphrase_on_device: Mutex::new(None),
            })
        }
    }

    impl crate::TrezorUiCallback for MockUiCallback {
        fn on_pin_request(&self) -> String {
            self.pin_response.clone()
        }

        fn on_passphrase_request(&self, on_device: bool) -> PassphraseResponse {
            *self.last_passphrase_on_device.lock().unwrap() = Some(on_device);
            self.passphrase_response
                .lock()
                .unwrap()
                .take()
                .expect("passphrase_response consumed twice")
        }
    }

    fn adapter_with(mock: Arc<MockUiCallback>) -> UiCallbackAdapter {
        UiCallbackAdapter { callback: mock }
    }

    #[test]
    fn test_pin_adapter_empty_string_is_cancel() {
        let mock = MockUiCallback::new("", PassphraseResponse::Cancel);
        let adapter = adapter_with(mock);
        assert_eq!(adapter.on_pin_request(), None);
    }

    #[test]
    fn test_pin_adapter_value_passes_through() {
        let mock = MockUiCallback::new("123456", PassphraseResponse::Cancel);
        let adapter = adapter_with(mock);
        assert_eq!(adapter.on_pin_request(), Some("123456".to_string()));
    }

    #[test]
    fn test_passphrase_adapter_cancel_maps_to_upstream_cancel() {
        let mock = MockUiCallback::new("", PassphraseResponse::Cancel);
        let adapter = adapter_with(Arc::clone(&mock));
        assert_eq!(
            adapter.on_passphrase_request(false),
            trezor_connect_rs::PassphraseResponse::Cancel
        );
        assert_eq!(*mock.last_passphrase_on_device.lock().unwrap(), Some(false));
    }

    #[test]
    fn test_passphrase_adapter_standard_maps_to_upstream_standard() {
        // The crucial case: standard wallet must reach the device as the
        // `Standard` variant, not `Cancel`, otherwise the device will think
        // the user cancelled.
        let mock = MockUiCallback::new("", PassphraseResponse::Standard);
        let adapter = adapter_with(mock);
        assert_eq!(
            adapter.on_passphrase_request(false),
            trezor_connect_rs::PassphraseResponse::Standard
        );
    }

    #[test]
    fn test_passphrase_adapter_hidden_passes_value() {
        let mock = MockUiCallback::new(
            "",
            PassphraseResponse::Hidden {
                value: "hunter2".to_string(),
            },
        );
        let adapter = adapter_with(mock);
        assert_eq!(
            adapter.on_passphrase_request(false),
            trezor_connect_rs::PassphraseResponse::Hidden {
                value: "hunter2".to_string()
            }
        );
    }

    #[test]
    fn test_passphrase_adapter_on_device_maps_to_upstream_on_device() {
        // On-device entry: the app defers passphrase entry to the Trezor, which
        // must reach the device as the `OnDevice` variant so the library acks
        // with `on_device = true` instead of sending a host passphrase.
        let mock = MockUiCallback::new("", PassphraseResponse::OnDevice);
        let adapter = adapter_with(mock);
        assert_eq!(
            adapter.on_passphrase_request(true),
            trezor_connect_rs::PassphraseResponse::OnDevice
        );
    }

    #[test]
    fn test_passphrase_adapter_forwards_on_device_flag() {
        let mock = MockUiCallback::new("", PassphraseResponse::Standard);
        let adapter = adapter_with(Arc::clone(&mock));
        let _ = adapter.on_passphrase_request(true);
        assert_eq!(*mock.last_passphrase_on_device.lock().unwrap(), Some(true));
    }

    // ========================================================================
    // Panicking (throwing) native callbacks
    // ========================================================================
    //
    // When UniFFI reports a callback failure to Rust (a Kotlin exception; the
    // Swift protocols cannot throw), its generated code panics on
    // the calling thread. The fakes below panic the same way. Every adapter
    // method and direct call has to turn that into the failure value of the
    // one call, never into an answer the device would accept.

    use crate::modules::trezor::implementation::{
        clear_native_credential, close_native_device, enumerate_native_devices, CallbackAdapter,
    };
    use crate::modules::trezor::implementation::{NativeSessions, PendingConnect};
    use crate::modules::trezor::test_transport::{Exchange, TestTransport};
    use crate::modules::trezor::{
        NativeDeviceInfo, TrezorCallMessageResult, TrezorGetAddressParams, TrezorTransportCallback,
        TrezorTransportReadResult, TrezorTransportWriteResult,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use trezor_connect_rs::protos::{common, MessageType};
    use trezor_connect_rs::{
        CallbackTransport, ConnectedDevice, DeviceInfo, Transport, TransportCallback, TransportType,
    };

    /// A native transport that works until told to throw.
    #[derive(Default)]
    struct FakeTransportCallback {
        /// Every method panics.
        throws: AtomicBool,
        /// Only `get_chunk_size` panics.
        chunk_size_throws: AtomicBool,
        /// `close_device` reports a failure without throwing.
        close_refused: AtomicBool,
        /// The next `close_device` throws, as an app does that forgets the
        /// handle and then fails to close it. Later closes find nothing open
        /// and succeed.
        close_throws_once: AtomicBool,
        close_calls: AtomicUsize,
        /// Whether the app holds a handle for the device.
        open: AtomicBool,
        /// Pauses the next `close_device`: it reports on the sender that it
        /// started, then waits for the receiver before it touches the handle.
        close_pause: Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
        chunk_reads: AtomicUsize,
        chunk_writes: AtomicUsize,
        /// The stored pairing credential.
        credential: Mutex<String>,
        /// Pauses the next `save_thp_credential` before it stores, like
        /// `close_pause`.
        save_pause: Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    }

    impl FakeTransportCallback {
        fn working() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn throwing() -> Arc<Self> {
            let callback = Self::default();
            callback.throws.store(true, Ordering::SeqCst);
            Arc::new(callback)
        }

        fn throwing_chunk_size() -> Arc<Self> {
            let callback = Self::default();
            callback.chunk_size_throws.store(true, Ordering::SeqCst);
            Arc::new(callback)
        }

        fn maybe_throw(&self, method: &str) {
            if self.throws.load(Ordering::SeqCst) {
                panic!("{method} threw");
            }
        }

        fn ok() -> TrezorTransportWriteResult {
            TrezorTransportWriteResult {
                success: true,
                error: String::new(),
                error_code: None,
            }
        }
    }

    impl TrezorTransportCallback for FakeTransportCallback {
        fn enumerate_devices(&self) -> Vec<NativeDeviceInfo> {
            self.maybe_throw("enumerate_devices");
            vec![NativeDeviceInfo {
                path: "usb:fake".to_string(),
                transport_type: "usb".to_string(),
                name: None,
                vendor_id: None,
                product_id: None,
            }]
        }

        fn open_device(&self, _path: String) -> TrezorTransportWriteResult {
            self.maybe_throw("open_device");
            self.open.store(true, Ordering::SeqCst);
            Self::ok()
        }

        fn close_device(&self, _path: String) -> TrezorTransportWriteResult {
            self.maybe_throw("close_device");
            self.close_calls.fetch_add(1, Ordering::SeqCst);
            let pause = self.close_pause.lock().unwrap().take();
            if let Some((started, resume)) = pause {
                started.send(()).unwrap();
                resume.recv().unwrap();
            }
            self.open.store(false, Ordering::SeqCst);
            if self.close_throws_once.swap(false, Ordering::SeqCst) {
                panic!("close_device threw");
            }
            if self.close_refused.load(Ordering::SeqCst) {
                return TrezorTransportWriteResult {
                    success: false,
                    error: "device busy".to_string(),
                    error_code: None,
                };
            }
            Self::ok()
        }

        fn read_chunk(&self, _path: String) -> TrezorTransportReadResult {
            self.maybe_throw("read_chunk");
            self.chunk_reads.fetch_add(1, Ordering::SeqCst);
            TrezorTransportReadResult {
                success: true,
                data: vec![1, 2, 3],
                error: String::new(),
                error_code: None,
            }
        }

        fn write_chunk(&self, _path: String, _data: Vec<u8>) -> TrezorTransportWriteResult {
            self.maybe_throw("write_chunk");
            self.chunk_writes.fetch_add(1, Ordering::SeqCst);
            Self::ok()
        }

        fn get_chunk_size(&self, _path: String) -> u32 {
            self.maybe_throw("get_chunk_size");
            if self.chunk_size_throws.load(Ordering::SeqCst) {
                panic!("get_chunk_size threw");
            }
            244
        }

        fn call_message(
            &self,
            _path: String,
            _message_type: u16,
            _data: Vec<u8>,
        ) -> Option<TrezorCallMessageResult> {
            self.maybe_throw("call_message");
            None
        }

        fn get_pairing_code(&self) -> String {
            self.maybe_throw("get_pairing_code");
            "123456".to_string()
        }

        fn save_thp_credential(&self, _device_id: String, credential_json: String) -> bool {
            self.maybe_throw("save_thp_credential");
            let pause = self.save_pause.lock().unwrap().take();
            if let Some((started, resume)) = pause {
                started.send(()).unwrap();
                resume.recv().unwrap();
            }
            *self.credential.lock().unwrap() = credential_json;
            true
        }

        fn load_thp_credential(&self, _device_id: String) -> Option<String> {
            self.maybe_throw("load_thp_credential");
            Some("{}".to_string())
        }

        fn log_debug(&self, _tag: String, _message: String) {
            self.maybe_throw("log_debug");
        }
    }

    fn test_adapter(callback: Arc<dyn TrezorTransportCallback>) -> CallbackAdapter {
        CallbackAdapter::new(callback, PendingConnect::new("usb:fake"))
    }

    #[test]
    fn test_transport_adapter_passes_working_callback_values_through() {
        let adapter = test_adapter(FakeTransportCallback::working());

        assert_eq!(adapter.enumerate_devices().len(), 1);
        assert!(adapter.open_device("usb:fake").success);
        assert!(adapter.close_device("usb:fake").success);
        assert_eq!(adapter.get_chunk_size("usb:fake"), 244);
        assert!(adapter.write_chunk("usb:fake", &[1]).success);
        let read = adapter.read_chunk("usb:fake");
        assert!(read.success);
        assert_eq!(read.data, vec![1, 2, 3]);
        assert!(adapter.call_message("usb:fake", 1, &[]).is_none());
        assert_eq!(adapter.get_pairing_code(), "123456");
        assert!(adapter.save_thp_credential("usb:fake", "{}"));
        assert_eq!(
            adapter.load_thp_credential("usb:fake"),
            Some("{}".to_string())
        );
        adapter.log_debug("TAG", "message");
    }

    #[test]
    fn test_transport_adapter_device_calls_fail_when_the_callback_throws() {
        let adapter = test_adapter(FakeTransportCallback::throwing());

        assert!(adapter.enumerate_devices().is_empty());

        let open = adapter.open_device("usb:fake");
        assert!(!open.success);
        assert_eq!(
            open.error,
            "Trezor open_device callback panicked: open_device threw"
        );

        let close = adapter.close_device("usb:fake");
        assert!(!close.success);
        assert_eq!(
            close.error,
            "Trezor close_device callback panicked: close_device threw"
        );
    }

    /// Keeps the warnings logged on this thread, so tests running in parallel
    /// cannot add to what one test reads.
    struct WarningLog;

    thread_local! {
        static WARNINGS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    impl log::Log for WarningLog {
        fn enabled(&self, metadata: &log::Metadata) -> bool {
            metadata.level() <= log::Level::Warn
        }

        fn log(&self, record: &log::Record) {
            if self.enabled(record.metadata()) {
                WARNINGS.with(|w| w.borrow_mut().push(record.args().to_string()));
            }
        }

        fn flush(&self) {}
    }

    #[test]
    fn test_transport_adapter_logs_a_close_the_app_refused() {
        // Host tests install no other logger, so this one is the process logger.
        let _ = log::set_logger(&WarningLog);
        log::set_max_level(log::LevelFilter::Warn);

        let callback = FakeTransportCallback::working();
        callback.close_refused.store(true, Ordering::SeqCst);
        let adapter = test_adapter(Arc::clone(&callback) as Arc<_>);

        let close = adapter.close_device("usb:fake");

        assert!(!close.success);
        let warnings = WARNINGS.with(|w| w.borrow().clone());
        assert!(
            warnings
                .iter()
                .any(|w| w == "[trezor] close_device(usb:fake) failed: device busy"),
            "{warnings:?}"
        );
    }

    #[test]
    fn test_transport_adapter_chunk_io_fails_when_the_callback_throws() {
        let callback = FakeTransportCallback::working();
        let adapter = test_adapter(Arc::clone(&callback) as Arc<_>);
        // A known chunk size, so only the read and the write themselves throw.
        assert_eq!(adapter.get_chunk_size("usb:fake"), 244);
        callback.throws.store(true, Ordering::SeqCst);

        let read = adapter.read_chunk("usb:fake");
        assert!(!read.success);
        assert!(read.data.is_empty());
        assert_eq!(
            read.error,
            "Trezor read_chunk callback panicked: read_chunk threw"
        );

        let write = adapter.write_chunk("usb:fake", &[1, 2, 3]);
        assert!(!write.success);
        assert_eq!(
            write.error,
            "Trezor write_chunk callback panicked: write_chunk threw"
        );
    }

    #[test]
    fn test_transport_adapter_refuses_chunk_io_while_the_chunk_size_is_unknown() {
        let callback = FakeTransportCallback::throwing_chunk_size();
        let adapter = test_adapter(Arc::clone(&callback) as Arc<_>);

        // The library needs a number; it gets the smallest supported size.
        assert_eq!(adapter.get_chunk_size("usb:fake"), 64);

        // Nothing reaches the device framed with that guess.
        let write = adapter.write_chunk("usb:fake", &[1, 2, 3]);
        assert!(!write.success);
        assert!(
            write.error.contains("get_chunk_size callback failed"),
            "{}",
            write.error
        );
        let read = adapter.read_chunk("usb:fake");
        assert!(!read.success);
        assert!(read.data.is_empty());
        assert!(
            read.error.contains("get_chunk_size callback failed"),
            "{}",
            read.error
        );
        assert_eq!(callback.chunk_writes.load(Ordering::SeqCst), 0);
        assert_eq!(callback.chunk_reads.load(Ordering::SeqCst), 0);

        // A later good answer lifts the refusal.
        callback.chunk_size_throws.store(false, Ordering::SeqCst);
        assert_eq!(adapter.get_chunk_size("usb:fake"), 244);
        assert!(adapter.write_chunk("usb:fake", &[1, 2, 3]).success);
        assert!(adapter.read_chunk("usb:fake").success);
        assert_eq!(callback.chunk_writes.load(Ordering::SeqCst), 1);
        assert_eq!(callback.chunk_reads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_transport_adapter_call_message_fails_instead_of_falling_back() {
        let adapter = test_adapter(FakeTransportCallback::throwing());

        // `None` would mean "not supported" and send the library down the
        // Protocol V1 chunk path.
        let result = adapter
            .call_message("ble:fake", 29, &[1])
            .expect("a failed call, not an unsupported one");
        assert!(!result.success);
        assert!(result.data.is_empty());
        assert_eq!(
            result.error,
            "Trezor call_message callback panicked: call_message threw"
        );
    }

    #[test]
    fn test_transport_adapter_pairing_and_credentials_fail_closed_when_the_callback_throws() {
        let adapter = test_adapter(FakeTransportCallback::throwing());

        // Empty is what the library reads as "pairing cancelled by user".
        assert_eq!(adapter.get_pairing_code(), "");
        assert!(!adapter.save_thp_credential("ble:fake", "{}"));
        assert_eq!(adapter.load_thp_credential("ble:fake"), None);
        // Returns instead of unwinding.
        adapter.log_debug("TAG", "message");
    }

    #[tokio::test]
    async fn test_callback_transport_reports_a_throwing_open_as_a_transport_error() {
        let mut transport =
            CallbackTransport::new(Arc::new(test_adapter(FakeTransportCallback::throwing())));
        transport.init().await.unwrap();

        let error = transport.acquire("usb:fake", None).await.unwrap_err();
        match TrezorError::from(error) {
            TrezorError::TransportError { error_details } => assert!(
                error_details.contains("open_device callback panicked: open_device threw"),
                "{error_details}"
            ),
            other => panic!("expected TransportError, got {other:?}"),
        }
    }

    /// Stores a session as `connect` does and returns the store.
    async fn publish(
        sessions: &NativeSessions,
        attempt: PendingConnect,
        device: ConnectedDevice,
        callback: &Arc<FakeTransportCallback>,
    ) -> (
        tokio::sync::Mutex<Option<ConnectedDevice>>,
        tokio::sync::Mutex<Option<String>>,
    ) {
        let stored = tokio::sync::Mutex::new(None);
        let path = tokio::sync::Mutex::new(None);
        sessions
            .publish(attempt, device, &stored, &path, callback.as_ref())
            .await
            .unwrap();
        (stored, path)
    }

    /// Opens "usb:fake" as `connect` does, up to the initialization.
    async fn open_session(
        sessions: &NativeSessions,
        callback: &Arc<FakeTransportCallback>,
    ) -> (PendingConnect, ConnectedDevice) {
        let attempt = PendingConnect::new("usb:fake");
        let mut transport = CallbackTransport::new(Arc::new(CallbackAdapter::new(
            Arc::clone(callback) as Arc<_>,
            attempt.clone(),
        )));
        transport.init().await.unwrap();
        sessions.begin(&attempt).await;
        let session = transport.acquire("usb:fake", None).await.unwrap();
        let info = DeviceInfo {
            id: "usb:fake".to_string(),
            transport_type: TransportType::Usb,
            name: None,
            path: "usb:fake".to_string(),
            label: None,
            model: None,
            is_bootloader: false,
        };
        (
            attempt,
            ConnectedDevice::new(info, Box::new(transport), session),
        )
    }

    /// Runs `close` until its native close is under way, starts a reconnect,
    /// lets the close finish, and returns what `close` returned.
    /// Polls `future` once and asserts that it is waiting, so a test checks the
    /// wait without depending on when a task runs.
    fn assert_waiting<F: std::future::Future + Unpin>(future: &mut F) {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let poll = std::pin::Pin::new(future).poll(&mut context);
        assert!(poll.is_pending(), "did not wait");
    }

    async fn reconnect_during<T: Send + 'static>(
        sessions: &Arc<NativeSessions>,
        callback: &Arc<FakeTransportCallback>,
        close: impl std::future::Future<Output = T> + Send + 'static,
    ) -> T {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        *callback.close_pause.lock().unwrap() = Some((started_tx, resume_rx));

        let closing = tokio::spawn(close);
        tokio::task::spawn_blocking(move || started_rx.recv().unwrap())
            .await
            .unwrap();
        let mut reconnect = Box::pin(open_session(sessions, callback));
        assert_waiting(&mut reconnect);
        resume_tx.send(()).unwrap();

        let result = closing.await.unwrap();
        reconnect.await;
        result
    }

    #[tokio::test]
    async fn test_disconnect_reports_a_close_that_threw_before_the_release() {
        let callback = FakeTransportCallback::throwing_chunk_size();
        let sessions = NativeSessions::default();
        let (attempt, device) = open_session(&sessions, &callback).await;
        let (device, path) = publish(&sessions, attempt, device, &callback).await;
        callback.close_throws_once.store(true, Ordering::SeqCst);

        let result = sessions
            .disconnect(&device, &path, Some(callback.as_ref()))
            .await;

        match result {
            Err(TrezorError::ConnectionError { error_details }) => assert_eq!(
                error_details,
                "Trezor close_device callback panicked: close_device threw"
            ),
            other => panic!("expected ConnectionError, got {other:?}"),
        }
        // The release still ran and closed again, finding nothing open.
        assert_eq!(callback.close_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_disconnect_leaves_the_handle_of_a_reconnect_open() {
        let callback = FakeTransportCallback::throwing_chunk_size();
        let sessions = Arc::new(NativeSessions::default());
        let (attempt, device) = open_session(&sessions, &callback).await;
        let (device, path) = publish(&sessions, attempt, device, &callback).await;
        callback.close_throws_once.store(true, Ordering::SeqCst);

        let result = reconnect_during(&sessions, &callback, {
            let (sessions, callback) = (Arc::clone(&sessions), Arc::clone(&callback));
            async move {
                sessions
                    .disconnect(&device, &path, Some(callback.as_ref()))
                    .await
            }
        })
        .await;

        assert!(result.is_err(), "{result:?}");
        assert!(callback.open.load(Ordering::SeqCst));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_failed_attempt_cleanup_leaves_the_handle_of_a_retry_open() {
        let callback = FakeTransportCallback::throwing_chunk_size();
        let sessions = Arc::new(NativeSessions::default());
        let (attempt, _device) = open_session(&sessions, &callback).await;

        reconnect_during(&sessions, &callback, {
            let (sessions, callback) = (Arc::clone(&sessions), Arc::clone(&callback));
            async move {
                let connected_path = tokio::sync::Mutex::new(None);
                sessions
                    .abandon(
                        attempt,
                        TrezorError::DeviceNotFound,
                        &connected_path,
                        callback.as_ref(),
                    )
                    .await
            }
        })
        .await;

        assert_eq!(callback.close_calls.load(Ordering::SeqCst), 1);
        assert!(callback.open.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_failed_attempt_closes_only_a_handle_nobody_else_uses() {
        let callback = FakeTransportCallback::throwing_chunk_size();
        let sessions = NativeSessions::default();
        let no_path = tokio::sync::Mutex::new(None);
        let stored_path = tokio::sync::Mutex::new(Some("usb:fake".to_string()));
        let closes = || callback.close_calls.load(Ordering::SeqCst);

        // The stored session uses the path.
        let (attempt, _device) = open_session(&sessions, &callback).await;
        sessions
            .abandon(
                attempt,
                TrezorError::DeviceNotFound,
                &stored_path,
                callback.as_ref(),
            )
            .await;
        assert_eq!(closes(), 0);

        // Another attempt uses the path: the last one to fail closes it.
        let (first, _first_device) = open_session(&sessions, &callback).await;
        let (second, _second_device) = open_session(&sessions, &callback).await;
        sessions
            .abandon(
                second,
                TrezorError::DeviceNotFound,
                &no_path,
                callback.as_ref(),
            )
            .await;
        assert_eq!(closes(), 0);
        sessions
            .abandon(
                first,
                TrezorError::DeviceNotFound,
                &no_path,
                callback.as_ref(),
            )
            .await;
        assert_eq!(closes(), 1);
        assert!(!callback.open.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_cancelled_attempt_no_longer_reaches_the_device() {
        let callback = FakeTransportCallback::throwing_chunk_size();
        let sessions = NativeSessions::default();
        let attempt = PendingConnect::new("usb:fake");
        // What the library holds while it runs the handshake.
        let handshake = CallbackAdapter::new(Arc::clone(&callback) as Arc<_>, attempt.clone());
        sessions.begin(&attempt).await;
        assert!(handshake.open_device("usb:fake").success);

        sessions
            .disconnect(
                &tokio::sync::Mutex::new(None),
                &tokio::sync::Mutex::new(None),
                Some(callback.as_ref()),
            )
            .await
            .unwrap();
        let _replacement = open_session(&sessions, &callback).await;
        let closes = callback.close_calls.load(Ordering::SeqCst);
        let reads = callback.chunk_reads.load(Ordering::SeqCst);
        let writes = callback.chunk_writes.load(Ordering::SeqCst);

        // The library's retry: close, reopen, talk, then clear the credential.
        assert!(!handshake.close_device("usb:fake").success);
        assert!(!handshake.open_device("usb:fake").success);
        assert!(!handshake.write_chunk("usb:fake", &[1]).success);
        assert!(!handshake.read_chunk("usb:fake").success);
        assert!(!handshake.call_message("usb:fake", 1, &[]).unwrap().success);
        assert_eq!(handshake.get_pairing_code(), "");
        assert!(!handshake.save_thp_credential("usb:fake", ""));

        assert_eq!(callback.close_calls.load(Ordering::SeqCst), closes);
        assert_eq!(callback.chunk_reads.load(Ordering::SeqCst), reads);
        assert_eq!(callback.chunk_writes.load(Ordering::SeqCst), writes);
        assert!(callback.open.load(Ordering::SeqCst));
        // A pairing that completed is not saved over the replacement's.
        assert!(!handshake.save_thp_credential("usb:fake", "{}"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_reconnect_waits_for_a_close_the_cancelled_attempt_is_in() {
        let callback = FakeTransportCallback::throwing_chunk_size();
        let sessions = Arc::new(NativeSessions::default());
        let attempt = PendingConnect::new("usb:fake");
        let handshake = CallbackAdapter::new(Arc::clone(&callback) as Arc<_>, attempt.clone());
        sessions.begin(&attempt).await;
        assert!(handshake.open_device("usb:fake").success);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        *callback.close_pause.lock().unwrap() = Some((started_tx, resume_rx));

        let retry = tokio::task::spawn_blocking(move || handshake.close_device("usb:fake").success);
        tokio::task::spawn_blocking(move || started_rx.recv().unwrap())
            .await
            .unwrap();
        sessions
            .disconnect(
                &tokio::sync::Mutex::new(None),
                &tokio::sync::Mutex::new(None),
                Some(callback.as_ref()),
            )
            .await
            .unwrap();
        let mut reconnect = Box::pin(open_session(&sessions, &callback));
        assert_waiting(&mut reconnect);
        resume_tx.send(()).unwrap();

        assert!(retry.await.unwrap());
        reconnect.await;
        assert!(callback.open.load(Ordering::SeqCst));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_reconnect_waits_for_a_credential_clear_the_cancelled_attempt_is_in() {
        let callback = FakeTransportCallback::throwing_chunk_size();
        let sessions = Arc::new(NativeSessions::default());
        let attempt = PendingConnect::new("usb:fake");
        let handshake = CallbackAdapter::new(Arc::clone(&callback) as Arc<_>, attempt.clone());
        sessions.begin(&attempt).await;
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        *callback.save_pause.lock().unwrap() = Some((started_tx, resume_rx));

        let clear =
            tokio::task::spawn_blocking(move || handshake.save_thp_credential("usb:fake", ""));
        tokio::task::spawn_blocking(move || started_rx.recv().unwrap())
            .await
            .unwrap();
        // Returns although the clear is still running.
        sessions
            .disconnect(
                &tokio::sync::Mutex::new(None),
                &tokio::sync::Mutex::new(None),
                Some(callback.as_ref()),
            )
            .await
            .unwrap();
        let attempt = PendingConnect::new("usb:fake");
        let mut reconnect = Box::pin(sessions.begin(&attempt));
        assert_waiting(&mut reconnect);
        resume_tx.send(()).unwrap();

        clear.await.unwrap();
        reconnect.await;
        let replacement = CallbackAdapter::new(Arc::clone(&callback) as Arc<_>, attempt);
        assert!(replacement.save_thp_credential("usb:fake", "new pairing"));
        assert_eq!(*callback.credential.lock().unwrap(), "new pairing");
    }

    #[tokio::test]
    async fn test_pairing_of_a_cancelled_attempt_is_not_saved_after_a_reconnect() {
        let callback = FakeTransportCallback::throwing_chunk_size();
        let sessions = NativeSessions::default();
        let attempt = PendingConnect::new("usb:fake");
        let handshake = CallbackAdapter::new(Arc::clone(&callback) as Arc<_>, attempt.clone());
        sessions.begin(&attempt).await;
        sessions
            .disconnect(
                &tokio::sync::Mutex::new(None),
                &tokio::sync::Mutex::new(None),
                Some(callback.as_ref()),
            )
            .await
            .unwrap();
        let other_path = PendingConnect::new("usb:other");
        sessions.begin(&other_path).await;
        // Without a reconnect to its path, a completed pairing is kept.
        assert!(handshake.save_thp_credential("usb:fake", "old pairing"));

        let attempt = PendingConnect::new("usb:fake");
        sessions.begin(&attempt).await;
        let replacement = CallbackAdapter::new(Arc::clone(&callback) as Arc<_>, attempt);
        assert!(replacement.save_thp_credential("usb:fake", "new pairing"));

        assert!(!handshake.save_thp_credential("usb:fake", "old pairing"));
        assert_eq!(*callback.credential.lock().unwrap(), "new pairing");
    }

    #[tokio::test]
    async fn test_cancelled_attempts_are_dropped_once_unused() {
        let callback = FakeTransportCallback::throwing_chunk_size();
        let sessions = NativeSessions::default();
        let (no_device, no_path) = (tokio::sync::Mutex::new(None), tokio::sync::Mutex::new(None));
        let disconnect = || sessions.disconnect(&no_device, &no_path, Some(callback.as_ref()));
        let unused = PendingConnect::new("usb:a");
        sessions.begin(&unused).await;
        let kept = PendingConnect::new("usb:b");
        let handshake = CallbackAdapter::new(Arc::clone(&callback) as Arc<_>, kept.clone());
        sessions.begin(&kept).await;
        disconnect().await.unwrap();
        drop(unused);

        // `connect` let go of the first; the second may still save a pairing.
        sessions.begin(&PendingConnect::new("usb:c")).await;
        assert_eq!(sessions.cancelled_count(), 1);

        // Cancelled between registering and its check of the earlier attempts:
        // it does not supersede itself, so a pairing it completed is kept.
        let late = PendingConnect::new("usb:d");
        let late_handshake = CallbackAdapter::new(Arc::clone(&callback) as Arc<_>, late.clone());
        sessions.register(&late).await;
        disconnect().await.unwrap();
        sessions.begin(&late).await;
        assert!(late_handshake.save_thp_credential("usb:d", "pairing"));
        drop(handshake);
    }

    #[tokio::test]
    async fn test_open_that_ends_after_the_cancel_is_closed() {
        let callback = FakeTransportCallback::throwing_chunk_size();
        let sessions = NativeSessions::default();
        let stored_path = tokio::sync::Mutex::new(None);
        let attempt = PendingConnect::new("usb:fake");
        sessions.begin(&attempt).await;
        sessions
            .disconnect(
                &tokio::sync::Mutex::new(None),
                &stored_path,
                Some(callback.as_ref()),
            )
            .await
            .unwrap();
        // The app's open was already running and succeeds only now.
        callback.open.store(true, Ordering::SeqCst);

        let error = sessions
            .abandon(
                attempt,
                TrezorError::DeviceNotFound,
                &stored_path,
                callback.as_ref(),
            )
            .await;

        assert!(!callback.open.load(Ordering::SeqCst));
        // The apps connect again after some errors, not after this one.
        assert!(matches!(error, TrezorError::UserCancelled), "{error:?}");
    }

    #[tokio::test]
    async fn test_disconnect_ends_a_connect_before_its_checks() {
        let sessions = NativeSessions::default();
        let stored_device = tokio::sync::Mutex::new(None);
        let stored_path = tokio::sync::Mutex::new(None);
        // `connect` registers first, then checks the manager and the device.
        let attempt = PendingConnect::new("usb:fake");
        sessions.register(&attempt).await;

        sessions
            .disconnect(&stored_device, &stored_path, None)
            .await
            .unwrap();

        let error = sessions
            .withdraw(attempt, TrezorError::DeviceNotFound)
            .await;
        assert!(matches!(error, TrezorError::UserCancelled), "{error:?}");
    }

    #[tokio::test]
    async fn test_a_connect_that_fails_its_checks_leaves_nothing_to_close() {
        let callback = FakeTransportCallback::working();
        let sessions = NativeSessions::default();
        let stored_device = tokio::sync::Mutex::new(None);
        let stored_path = tokio::sync::Mutex::new(None);
        let attempt = PendingConnect::new("usb:fake");
        sessions.register(&attempt).await;

        let error = sessions
            .withdraw(attempt, TrezorError::DeviceNotFound)
            .await;
        assert!(matches!(error, TrezorError::DeviceNotFound), "{error:?}");

        // A later disconnect finds no attempt and closes nothing.
        sessions
            .disconnect(&stored_device, &stored_path, Some(callback.as_ref()))
            .await
            .unwrap();
        assert_eq!(callback.close_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_disconnect_ends_a_pending_connect() {
        let callback = FakeTransportCallback::throwing_chunk_size();
        let sessions = NativeSessions::default();
        let stored_device = tokio::sync::Mutex::new(None);
        let stored_path = tokio::sync::Mutex::new(None);
        let (attempt, device) = open_session(&sessions, &callback).await;

        // Closes the device under the attempt, so its pending read fails.
        sessions
            .disconnect(&stored_device, &stored_path, Some(callback.as_ref()))
            .await
            .unwrap();
        assert!(!callback.open.load(Ordering::SeqCst));

        // Even an attempt that got its answer before that stores nothing.
        let result = sessions
            .publish(
                attempt,
                device,
                &stored_device,
                &stored_path,
                callback.as_ref(),
            )
            .await;
        assert!(
            matches!(result, Err(TrezorError::UserCancelled)),
            "{result:?}"
        );
        assert!(stored_device.lock().await.is_none());
        assert!(stored_path.lock().await.is_none());

        // The next attempt is not affected.
        let (attempt, device) = open_session(&sessions, &callback).await;
        sessions
            .publish(
                attempt,
                device,
                &stored_device,
                &stored_path,
                callback.as_ref(),
            )
            .await
            .unwrap();
        assert!(stored_device.lock().await.is_some());
        assert_eq!(stored_path.lock().await.as_deref(), Some("usb:fake"));
        assert!(callback.open.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_callback_transport_writes_nothing_when_the_chunk_size_callback_throws() {
        let callback = FakeTransportCallback::throwing_chunk_size();
        let mut transport =
            CallbackTransport::new(Arc::new(test_adapter(Arc::clone(&callback) as Arc<_>)));
        transport.init().await.unwrap();

        // THP detection fails on the refused write and the library falls back
        // to Protocol V1, so a session is still handed out.
        let session = transport.acquire("usb:fake", None).await.unwrap();

        let error = transport
            .call(&session, MessageType::GetAddress as u16, &[1, 2, 3])
            .await
            .unwrap_err();
        match TrezorError::from(error) {
            TrezorError::TransportError { error_details } => assert!(
                error_details.contains("get_chunk_size callback failed"),
                "{error_details}"
            ),
            other => panic!("expected TransportError, got {other:?}"),
        }
        assert_eq!(callback.chunk_writes.load(Ordering::SeqCst), 0);
        assert_eq!(callback.chunk_reads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn test_scan_enumeration_reports_a_throwing_callback_as_a_transport_error() {
        let working = FakeTransportCallback::working();
        assert_eq!(enumerate_native_devices(working.as_ref()).unwrap().len(), 1);

        let throwing = FakeTransportCallback::throwing();
        match enumerate_native_devices(throwing.as_ref()) {
            Err(TrezorError::TransportError { error_details }) => assert_eq!(
                error_details,
                "Trezor enumerate_devices callback panicked: enumerate_devices threw"
            ),
            other => panic!("expected TransportError, got {other:?}"),
        }
    }

    #[test]
    fn test_disconnect_close_reports_a_throwing_callback_as_a_connection_error() {
        let working = FakeTransportCallback::working();
        close_native_device(working.as_ref(), "usb:fake".to_string()).unwrap();

        let throwing = FakeTransportCallback::throwing();
        match close_native_device(throwing.as_ref(), "usb:fake".to_string()) {
            Err(TrezorError::ConnectionError { error_details }) => assert_eq!(
                error_details,
                "Trezor close_device callback panicked: close_device threw"
            ),
            other => panic!("expected ConnectionError, got {other:?}"),
        }
    }

    #[test]
    fn test_clear_credentials_reports_a_throwing_callback_as_an_io_error() {
        let working = FakeTransportCallback::working();
        clear_native_credential(working.as_ref(), "ble:fake").unwrap();

        let throwing = FakeTransportCallback::throwing();
        match clear_native_credential(throwing.as_ref(), "ble:fake") {
            Err(TrezorError::IoError { error_details }) => assert_eq!(
                error_details,
                "Trezor save_thp_credential callback panicked: save_thp_credential threw"
            ),
            other => panic!("expected IoError, got {other:?}"),
        }
    }

    /// A UI callback whose every method throws.
    struct ThrowingUiCallback;

    impl crate::TrezorUiCallback for ThrowingUiCallback {
        fn on_pin_request(&self) -> String {
            panic!("on_pin_request threw");
        }

        fn on_passphrase_request(&self, _on_device: bool) -> PassphraseResponse {
            panic!("on_passphrase_request threw");
        }
    }

    fn throwing_ui_adapter() -> Arc<UiCallbackAdapter> {
        Arc::new(UiCallbackAdapter {
            callback: Arc::new(ThrowingUiCallback),
        })
    }

    #[test]
    fn test_pin_adapter_throwing_callback_is_cancel() {
        assert_eq!(throwing_ui_adapter().on_pin_request(), None);
    }

    #[test]
    fn test_passphrase_adapter_throwing_callback_is_cancel_not_standard() {
        // `Standard` would open the standard wallet in place of the one the
        // user meant to unlock.
        for on_device in [false, true] {
            assert_eq!(
                throwing_ui_adapter().on_passphrase_request(on_device),
                trezor_connect_rs::PassphraseResponse::Cancel
            );
        }
    }

    fn get_address_params() -> TrezorGetAddressParams {
        TrezorGetAddressParams {
            path: "m/84'/0'/0'/0/0".to_string(),
            coin: None,
            show_on_trezor: false,
            script_type: None,
            cross_chain: false,
        }
    }

    #[tokio::test]
    async fn test_throwing_pin_callback_cancels_without_answering_the_device() {
        let (manager, transport) = TestTransport::manager_with_ui(
            vec![Exchange::new(
                MessageType::GetAddress,
                MessageType::PinMatrixRequest,
                common::PinMatrixRequest { r#type: None },
            )],
            Some(throwing_ui_adapter()),
        );

        let error = manager.get_address(get_address_params()).await.unwrap_err();

        assert!(matches!(error, TrezorError::PinCancelled), "{error:?}");
        // Only the request went out: no PinMatrixAck with a made-up PIN.
        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, MessageType::GetAddress as u16);
        transport.assert_finished();
    }

    #[tokio::test]
    async fn test_throwing_passphrase_callback_cancels_without_answering_the_device() {
        let (manager, transport) = TestTransport::manager_with_ui(
            vec![Exchange::new(
                MessageType::GetAddress,
                MessageType::PassphraseRequest,
                common::PassphraseRequest { on_device: None },
            )],
            Some(throwing_ui_adapter()),
        );

        let error = manager.get_address(get_address_params()).await.unwrap_err();

        assert!(
            matches!(error, TrezorError::PassphraseCancelled),
            "{error:?}"
        );
        // Only the request went out: no PassphraseAck, so no empty passphrase
        // that would open the standard wallet.
        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, MessageType::GetAddress as u16);
        transport.assert_finished();
    }
}
