//! The Electrum side of a sync. Everything here blocks and runs with no wallet lock held.

use std::sync::Arc;
use std::time::Duration;

use bdk_chain::spk_client::{FullScanRequest, FullScanResponse, SyncRequest, SyncResponse};
use bdk_electrum::electrum_client::{self, ConfigBuilder, ElectrumApi};
use bdk_electrum::BdkElectrumClient;
use bdk_wallet::KeychainKind;
use bitcoin::blockdata::constants::genesis_block;
use bitcoin::{Network, Transaction};

use super::errors::OnchainWalletError;

/// Connect, read and write timeout of the Electrum socket. ldk-node's default.
pub(super) const ELECTRUM_TIMEOUT: Duration = Duration::from_secs(10);
/// A call that fails for another reason than a server error is tried once more: electrum-client
/// waits 2 s, opens a new connection and repeats it. So a socket that died while the app was
/// in the background does not fail the first sync after it, and a call to a dead server
/// fails after about two timeouts.
const ELECTRUM_RETRIES: u8 = 1;
/// Script hashes per Electrum batch request. ldk-node's `BDK_ELECTRUM_CLIENT_BATCH_SIZE`.
pub(super) const BATCH_SIZE: usize = 5;
/// Unused scripts in a row that end a full scan of a keychain. ldk-node's
/// `BDK_CLIENT_STOP_GAP`.
pub(super) const DEFAULT_STOP_GAP: u32 = 20;
/// Upper bound for a caller's stop gap, to keep one scan's request count sane.
pub(super) const MAX_STOP_GAP: u32 = 1_000;

/// What a sync needs from a server. A trait so tests can stand in for Electrum.
pub(super) trait ChainSource: Send + Sync {
    /// Hands over transactions the wallet already has, so they are not fetched again.
    fn populate_tx_cache(&self, txs: Vec<Arc<Transaction>>);

    fn full_scan(
        &self,
        request: FullScanRequest<KeychainKind>,
        stop_gap: usize,
    ) -> Result<FullScanResponse<KeychainKind>, OnchainWalletError>;

    fn sync(
        &self,
        request: SyncRequest<(KeychainKind, u32)>,
    ) -> Result<SyncResponse, OnchainWalletError>;
}

/// Opens a connection to a server and checks it serves `network`.
pub(super) type Connector =
    Arc<dyn Fn(&str, Network) -> Result<Arc<dyn ChainSource>, OnchainWalletError> + Send + Sync>;

struct ElectrumSource {
    client: BdkElectrumClient<electrum_client::Client>,
}

impl ChainSource for ElectrumSource {
    fn populate_tx_cache(&self, txs: Vec<Arc<Transaction>>) {
        self.client.populate_tx_cache(txs);
    }

    fn full_scan(
        &self,
        request: FullScanRequest<KeychainKind>,
        stop_gap: usize,
    ) -> Result<FullScanResponse<KeychainKind>, OnchainWalletError> {
        // `true` fetches the previous outputs of the wallet's transactions, which fees need.
        self.client
            .full_scan(request, stop_gap, BATCH_SIZE, true)
            .map_err(|error| map_electrum_error(&error))
    }

    fn sync(
        &self,
        request: SyncRequest<(KeychainKind, u32)>,
    ) -> Result<SyncResponse, OnchainWalletError> {
        self.client
            .sync(request, BATCH_SIZE, true)
            .map_err(|error| map_electrum_error(&error))
    }
}

/// Checks the shape of a server URL without resolving or connecting.
pub(super) fn validate_server_url(url: &str) -> Result<String, OnchainWalletError> {
    let url = url.trim();
    let address = url
        .strip_prefix("ssl://")
        .or_else(|| url.strip_prefix("tcp://"))
        .unwrap_or(url);
    let valid = !address.is_empty()
        && !address.contains("://")
        && !address.chars().any(char::is_whitespace)
        && address
            .rsplit_once(':')
            .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok());
    if valid {
        Ok(url.to_string())
    } else {
        Err(OnchainWalletError::InvalidServerUrl)
    }
}

/// Connects to an Electrum server. electrum-client 0.25 sends `server.version` first on every
/// new connection, reconnects included.
pub(super) fn connect_electrum(
    url: &str,
    network: Network,
) -> Result<Arc<dyn ChainSource>, OnchainWalletError> {
    let config = ConfigBuilder::new()
        .timeout(Some(ELECTRUM_TIMEOUT))
        .retry(ELECTRUM_RETRIES)
        .build();
    let client = electrum_client::Client::from_config(url, config)
        .map_err(|error| map_connect_error(&error))?;
    // A server of another network would answer every script with "no history", and the
    // wallet would show an empty balance as if it were true.
    let genesis = client
        .block_header(0)
        .map_err(|error| map_electrum_error(&error))?;
    if genesis.block_hash() != genesis_block(network).block_hash() {
        return Err(OnchainWalletError::ServerNetworkMismatch);
    }
    Ok(Arc::new(ElectrumSource {
        client: BdkElectrumClient::new(client),
    }))
}

fn is_timeout(error: &electrum_client::Error) -> bool {
    let timed_out = |kind: std::io::ErrorKind| {
        matches!(
            kind,
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        )
    };
    match error {
        electrum_client::Error::IOError(error) => timed_out(error.kind()),
        electrum_client::Error::SharedIOError(error) => timed_out(error.kind()),
        // electrum-client lists the attempts before the last one and drops the last error,
        // so the newest one it kept decides.
        electrum_client::Error::AllAttemptsErrored(errors) => errors.last().is_some_and(is_timeout),
        _ => false,
    }
}

fn is_connection_error(error: &electrum_client::Error) -> bool {
    match error {
        // The server answered, so the connection works.
        electrum_client::Error::Protocol(_)
        | electrum_client::Error::Hex(_)
        | electrum_client::Error::Bitcoin(_)
        | electrum_client::Error::AlreadySubscribed(_)
        | electrum_client::Error::NotSubscribed(_)
        | electrum_client::Error::InvalidResponse(_)
        | electrum_client::Error::Message(_) => false,
        electrum_client::Error::JSON(error) => error.is_eof(),
        electrum_client::Error::AllAttemptsErrored(errors) => {
            errors.is_empty() || errors.iter().any(is_connection_error)
        }
        // I/O, TLS, DNS and the client's own channel errors.
        _ => true,
    }
}

/// What an error says, for the app. A server's own message is left out: it is free text
/// that can name a transaction or an address, and it is logged at debug level instead.
fn describe(error: &electrum_client::Error) -> String {
    match error {
        electrum_client::Error::IOError(error) => format!("I/O error: {}", error.kind()),
        electrum_client::Error::SharedIOError(error) => format!("I/O error: {}", error.kind()),
        electrum_client::Error::JSON(_) => "the server sent invalid JSON".into(),
        electrum_client::Error::Hex(_) | electrum_client::Error::Bitcoin(_) => {
            "the server sent data that does not decode".into()
        }
        electrum_client::Error::Protocol(_) => "the server returned an error".into(),
        electrum_client::Error::InvalidResponse(_) => {
            "the server sent an unexpected response".into()
        }
        electrum_client::Error::Message(_) => "the server's data failed a check".into(),
        electrum_client::Error::AlreadySubscribed(_) | electrum_client::Error::NotSubscribed(_) => {
            "subscription error".into()
        }
        electrum_client::Error::InvalidDNSNameError(_) | electrum_client::Error::MissingDomain => {
            "the server name is not valid for TLS".into()
        }
        electrum_client::Error::AllAttemptsErrored(errors) => match errors.last() {
            Some(error) => describe(error),
            None => "the connection failed".into(),
        },
        // TLS setup and handshake errors, and the client's own channel errors.
        _ => "the connection failed".into(),
    }
}

fn map_connect_error(error: &electrum_client::Error) -> OnchainWalletError {
    log::debug!("onchain wallet: electrum connect error: {error}");
    if is_timeout(error) {
        return OnchainWalletError::Timeout;
    }
    OnchainWalletError::Connection {
        reason: describe(error),
    }
}

pub(super) fn map_electrum_error(error: &electrum_client::Error) -> OnchainWalletError {
    log::debug!("onchain wallet: electrum error: {error}");
    if is_timeout(error) {
        OnchainWalletError::Timeout
    } else if is_connection_error(error) {
        OnchainWalletError::Connection {
            reason: describe(error),
        }
    } else {
        OnchainWalletError::SyncFailed {
            reason: describe(error),
        }
    }
}

/// Whether the connection behind an error should be dropped and opened again.
pub(super) fn needs_reconnect(error: &OnchainWalletError) -> bool {
    matches!(
        error,
        OnchainWalletError::Timeout | OnchainWalletError::Connection { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error as IoError, ErrorKind};

    fn io(kind: ErrorKind) -> electrum_client::Error {
        electrum_client::Error::IOError(IoError::new(kind, "test"))
    }

    #[test]
    fn socket_timeouts_map_to_timeout() {
        for kind in [ErrorKind::TimedOut, ErrorKind::WouldBlock] {
            assert_eq!(map_electrum_error(&io(kind)), OnchainWalletError::Timeout);
            assert_eq!(map_connect_error(&io(kind)), OnchainWalletError::Timeout);
        }
        // After a retry the newest error electrum-client kept decides.
        let retried = electrum_client::Error::AllAttemptsErrored(vec![
            io(ErrorKind::ConnectionReset),
            io(ErrorKind::TimedOut),
        ]);
        assert_eq!(map_electrum_error(&retried), OnchainWalletError::Timeout);
        assert!(needs_reconnect(&OnchainWalletError::Timeout));
    }

    #[test]
    fn lost_connections_map_to_connection() {
        let errors = [
            io(ErrorKind::ConnectionRefused),
            io(ErrorKind::BrokenPipe),
            electrum_client::Error::MissingDomain,
            electrum_client::Error::AllAttemptsErrored(Vec::new()),
            electrum_client::Error::AllAttemptsErrored(vec![
                io(ErrorKind::TimedOut),
                io(ErrorKind::ConnectionRefused),
            ]),
        ];
        for error in errors {
            let mapped = map_electrum_error(&error);
            assert!(
                matches!(mapped, OnchainWalletError::Connection { .. }),
                "{error:?} gave {mapped:?}"
            );
            assert!(needs_reconnect(&mapped));
        }
    }

    #[test]
    fn server_answers_map_to_sync_failed_and_keep_the_connection() {
        let errors = [
            electrum_client::Error::Protocol(serde_json::json!({ "code": 1 })),
            electrum_client::Error::InvalidResponse(serde_json::json!(null)),
            electrum_client::Error::Message("unexpected txid".into()),
        ];
        for error in errors {
            let mapped = map_electrum_error(&error);
            assert!(
                matches!(mapped, OnchainWalletError::SyncFailed { .. }),
                "{error:?} gave {mapped:?}"
            );
            assert!(!needs_reconnect(&mapped));
        }
    }

    #[test]
    fn server_urls_are_checked_by_shape_only() {
        for url in [
            "tcp://127.0.0.1:60001",
            "ssl://electrum.example.com:50002",
            "electrum.example.com:50001",
            "  ssl://[::1]:50002 ",
        ] {
            assert_eq!(validate_server_url(url).as_deref(), Ok(url.trim()), "{url}");
        }
        for url in [
            "",
            " ",
            "tcp://",
            "ssl://host",
            "ssl://host:",
            "ssl://host:70000",
            "https://host:443",
            "tcp://ho st:1",
            "tcp://:1",
        ] {
            assert_eq!(
                validate_server_url(url),
                Err(OnchainWalletError::InvalidServerUrl),
                "{url}"
            );
        }
    }

    #[test]
    fn connecting_to_a_closed_port_fails_fast_with_a_typed_error() {
        let started = std::time::Instant::now();
        let error = connect_electrum("tcp://127.0.0.1:9", Network::Regtest)
            .err()
            .expect("nothing listens on the discard port");
        assert!(
            matches!(
                error,
                OnchainWalletError::Connection { .. } | OnchainWalletError::Timeout
            ),
            "{error:?}"
        );
        assert!(started.elapsed() < ELECTRUM_TIMEOUT * 4);
    }
}
