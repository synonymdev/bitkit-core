//! The Electrum side of a sync and of a send. Everything here blocks and runs with no wallet
//! lock held.

use std::sync::Arc;
use std::time::Duration;

use bdk_chain::spk_client::{FullScanRequest, FullScanResponse, SyncRequest, SyncResponse};
use bdk_chain::ConfirmationBlockTime;
use bdk_electrum::electrum_client::{self, ConfigBuilder, ElectrumApi};
use bdk_electrum::BdkElectrumClient;
use bdk_wallet::KeychainKind;
use bitcoin::blockdata::constants::genesis_block;
use bitcoin::{Network, Script, Transaction, Txid};

use super::batching::{BatchingClient, StillWanted, MAX_BATCH};
use super::errors::OnchainWalletError;
use super::types::OnchainBroadcastRejection;

/// Connect, read and write timeout of the Electrum socket. ldk-node's default.
pub(super) const ELECTRUM_TIMEOUT: Duration = Duration::from_secs(10);
/// A read that fails for another reason than a server error is tried once more: electrum-client
/// waits 2 s, opens a new connection and repeats it. So a socket that died while the app was
/// in the background does not fail the first sync after it, and a call to a dead server
/// fails after about two timeouts, or four when it was a large batch (see [`BatchingClient`]).
/// A broadcast goes out on a connection of its own that never
/// repeats a request (see [`Broadcaster`]).
const ELECTRUM_RETRIES: u8 = 1;
/// Unused scripts in a row that end a full scan of a keychain. ldk-node's
/// `BDK_CLIENT_STOP_GAP`.
pub(super) const DEFAULT_STOP_GAP: u32 = 20;
/// Upper bound for a caller's stop gap, to keep one scan's request count sane.
pub(super) const MAX_STOP_GAP: u32 = 1_000;
/// A script's history longer than this does not say a transaction is missing from it. The
/// scripts asked about are the wallet's own, whose histories are a few entries long.
const MAX_HISTORY_FOR_LOOKUP: usize = 1_000;

/// What a sync needs from a server. A trait so tests can stand in for Electrum.
pub(super) trait ChainSource: Send + Sync {
    /// Starts a sync that goes on while `wanted` says so. Once it does not, `full_scan` and
    /// `sync` end between two requests.
    ///
    /// Hands over the transactions the wallet already has and the blocks they are proven to
    /// be in, so neither is fetched again. A block counts only while the server still has it
    /// at that height.
    fn begin_sync(
        &self,
        txs: Vec<Arc<Transaction>>,
        blocks: Vec<(Txid, ConfirmationBlockTime)>,
        wanted: StillWanted,
    );

    fn full_scan(
        &self,
        request: FullScanRequest<KeychainKind>,
        stop_gap: usize,
    ) -> Result<FullScanResponse<KeychainKind>, OnchainWalletError>;

    fn sync(
        &self,
        request: SyncRequest<(KeychainKind, u32)>,
    ) -> Result<SyncResponse, OnchainWalletError>;

    /// Opens the connection one broadcast goes out on and checks that it answers, with a
    /// request that changes nothing. Every broadcast has its own, so a slow or broken one
    /// does nothing to another.
    fn open_broadcast(&self) -> Result<Box<dyn Broadcaster>, OnchainWalletError>;

    /// Whether the server lists `txid` in the history of `script`, which the transaction
    /// pays or spends from: `Some(true)` in the mempool or a block, `Some(false)` when the
    /// history lacks it, `None` when the server's answer does not say (a history too long
    /// to judge by, a request the server refuses). Histories are what a sync reads, and
    /// unlike a lookup by txid they do not come from a server's cache of transactions it
    /// once had. An error when the connection failed.
    fn transaction_listed(
        &self,
        txid: Txid,
        script: &Script,
    ) -> Result<Option<bool>, OnchainWalletError>;

    /// The server's fee estimate for each confirmation target, in BTC per 1000 vbytes as
    /// Electrum reports it. `None` where the server has none.
    fn estimate_fees(&self, targets: &[u16]) -> Result<Vec<Option<f64>>, OnchainWalletError>;
}

/// A checked connection that carries one broadcast.
pub(super) trait Broadcaster: Send {
    /// Hands `tx` to the server and says what it answered. One call is one attempt: the
    /// request goes out at most once, and a lost answer is [`BroadcastReply::Unknown`]. An
    /// implementation must not send it again on its own: a refusal of the second copy
    /// ("inputs missing", because the first one arrived) would be read as a refusal of
    /// the payment.
    fn broadcast(self: Box<Self>, tx: &Transaction) -> BroadcastReply;
}

/// What a server answered to a broadcast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BroadcastReply {
    /// It took the transaction, or says it already has it.
    Accepted,
    /// It named a reason this code knows for refusing the transaction.
    Rejected(OnchainBroadcastRejection),
    /// No answer, or one this code cannot read. The transaction may be in the network.
    Unknown,
}

/// Opens a connection to a server and checks it serves `network`.
pub(super) type Connector =
    Arc<dyn Fn(&str, Network) -> Result<Arc<dyn ChainSource>, OnchainWalletError> + Send + Sync>;

struct ElectrumSource {
    client: BdkElectrumClient<BatchingClient<electrum_client::Client>>,
    url: String,
}

/// A connection that sends every request once, unlike the one syncs use.
struct ElectrumBroadcaster {
    client: electrum_client::Client,
}

/// A client that sends every request once. electrum-client's `retry` is the number of
/// times it opens a new connection and sends a failed request again.
fn connect_without_retries(url: &str) -> Result<electrum_client::Client, electrum_client::Error> {
    let config = ConfigBuilder::new()
        .timeout(Some(ELECTRUM_TIMEOUT))
        .retry(0)
        .build();
    electrum_client::Client::from_config(url, config)
}

impl Broadcaster for ElectrumBroadcaster {
    fn broadcast(self: Box<Self>, tx: &Transaction) -> BroadcastReply {
        let expected = tx.compute_txid();
        match self.client.transaction_broadcast(tx) {
            Ok(txid) if txid == expected => BroadcastReply::Accepted,
            Ok(_) => {
                log::warn!("onchain wallet: the server answered a broadcast with another txid");
                BroadcastReply::Unknown
            }
            Err(error) => {
                // The server's words stay at debug level: they can quote the transaction.
                log::debug!("onchain wallet: broadcast error: {error}");
                classify_broadcast_error(&error)
            }
        }
    }
}

impl ChainSource for ElectrumSource {
    fn begin_sync(
        &self,
        txs: Vec<Arc<Transaction>>,
        blocks: Vec<(Txid, ConfirmationBlockTime)>,
        wanted: StillWanted,
    ) {
        self.client
            .populate_anchor_cache(blocks.into_iter().map(|(txid, block)| (txid, [block])));
        self.client.inner.begin_sync(&txs, wanted);
        self.client.populate_tx_cache(txs);
    }

    fn full_scan(
        &self,
        request: FullScanRequest<KeychainKind>,
        stop_gap: usize,
    ) -> Result<FullScanResponse<KeychainKind>, OnchainWalletError> {
        // `true` fetches the previous outputs of the wallet's transactions, which fees need.
        let found = self
            .client
            .full_scan(request, stop_gap, MAX_BATCH, true)
            .map_err(|error| map_electrum_error(&error));
        self.client.inner.drop_unused();
        found
    }

    fn sync(
        &self,
        request: SyncRequest<(KeychainKind, u32)>,
    ) -> Result<SyncResponse, OnchainWalletError> {
        let found = self
            .client
            .sync(request, MAX_BATCH, true)
            .map_err(|error| map_electrum_error(&error));
        self.client.inner.drop_unused();
        found
    }

    fn open_broadcast(&self) -> Result<Box<dyn Broadcaster>, OnchainWalletError> {
        let client =
            connect_without_retries(&self.url).map_err(|error| map_connect_error(&error))?;
        client.ping().map_err(|error| map_electrum_error(&error))?;
        Ok(Box::new(ElectrumBroadcaster { client }))
    }

    fn transaction_listed(
        &self,
        txid: Txid,
        script: &Script,
    ) -> Result<Option<bool>, OnchainWalletError> {
        match self.client.inner.script_get_history(script) {
            Ok(history) => {
                if history.iter().any(|entry| entry.tx_hash == txid) {
                    Ok(Some(true))
                } else if history.len() > MAX_HISTORY_FOR_LOOKUP {
                    Ok(None)
                } else {
                    Ok(Some(false))
                }
            }
            // The server answered, with a refusal: electrs does for a history over its limit.
            Err(electrum_client::Error::Protocol(reply)) => {
                log::debug!("onchain wallet: history lookup error: {reply}");
                Ok(None)
            }
            Err(error) => Err(map_electrum_error(&error)),
        }
    }

    fn estimate_fees(&self, targets: &[u16]) -> Result<Vec<Option<f64>>, OnchainWalletError> {
        let numbers: Vec<usize> = targets.iter().map(|target| usize::from(*target)).collect();
        match self.client.inner.batch_estimate_fee(numbers) {
            Ok(estimates) if estimates.len() == targets.len() => Ok(estimates
                .into_iter()
                .map(|estimate| (estimate.is_finite() && estimate > 0.0).then_some(estimate))
                .collect()),
            Ok(_) => Err(OnchainWalletError::SyncFailed {
                reason: "the server sent an unexpected response".into(),
            }),
            // The server answered that it has no estimates.
            Err(electrum_client::Error::Protocol(reply)) => {
                log::debug!("onchain wallet: fee estimate error: {reply}");
                Ok(vec![None; targets.len()])
            }
            Err(error) => Err(map_electrum_error(&error)),
        }
    }
}

/// A server's error reply as lowercase text. Servers send an object with a `message`, or a
/// bare string, and some wrap bitcoind's JSON in that string.
fn reply_text(reply: &serde_json::Value) -> String {
    match reply {
        serde_json::Value::String(text) => text.to_lowercase(),
        other => other.to_string().to_lowercase(),
    }
}

/// Replies that mean the node has the transaction already: in its mempool, or in a block.
/// The broadcast did what it was for.
const ALREADY_KNOWN_REPLIES: &[&str] = &[
    "txn-already-in-mempool",
    "txn-already-known",
    "already in mempool",
    "already in block chain",
    "already in the block chain",
    "already in utxo set",
    "transaction already known",
];

/// bitcoind's reasons for refusing a transaction, by what they mean for the wallet. Every
/// pattern has a letter that is no hex digit, so none can match inside a transaction or txid
/// that a server quotes in its reply.
const REJECTION_REPLIES: &[(&str, OnchainBroadcastRejection)] = &[
    (
        "min relay fee not met",
        OnchainBroadcastRejection::FeeTooLow,
    ),
    (
        "mempool min fee not met",
        OnchainBroadcastRejection::FeeTooLow,
    ),
    ("insufficient fee", OnchainBroadcastRejection::FeeTooLow),
    (
        "insufficient priority",
        OnchainBroadcastRejection::FeeTooLow,
    ),
    ("txn-mempool-conflict", OnchainBroadcastRejection::Conflict),
    (
        "bad-txns-inputs-missingorspent",
        OnchainBroadcastRejection::MissingInputs,
    ),
    ("missing-inputs", OnchainBroadcastRejection::MissingInputs),
    ("missing inputs", OnchainBroadcastRejection::MissingInputs),
    (
        "too-long-mempool-chain",
        OnchainBroadcastRejection::TooLongMempoolChain,
    ),
    (
        "too many unconfirmed ancestors",
        OnchainBroadcastRejection::TooLongMempoolChain,
    ),
    (
        "too many descendants",
        OnchainBroadcastRejection::TooLongMempoolChain,
    ),
    (
        "replacement-adds-unconfirmed",
        OnchainBroadcastRejection::Policy,
    ),
    (
        "too many potential replacements",
        OnchainBroadcastRejection::Policy,
    ),
    ("max-fee-exceeded", OnchainBroadcastRejection::Policy),
    ("fee exceeds maximum", OnchainBroadcastRejection::Policy),
    (
        "non-mandatory-script-verify-flag",
        OnchainBroadcastRejection::Policy,
    ),
    ("scriptsig-not-pushonly", OnchainBroadcastRejection::Policy),
    ("scriptpubkey", OnchainBroadcastRejection::Policy),
    (
        "bad-txns-nonstandard-inputs",
        OnchainBroadcastRejection::Policy,
    ),
    ("bad-witness-nonstandard", OnchainBroadcastRejection::Policy),
    ("tx-size", OnchainBroadcastRejection::Policy),
    ("dust", OnchainBroadcastRejection::Policy),
    ("non-final", OnchainBroadcastRejection::Invalid),
    ("non-bip68-final", OnchainBroadcastRejection::Invalid),
    (
        "mandatory-script-verify-flag",
        OnchainBroadcastRejection::Invalid,
    ),
    ("bad-txns-in-belowout", OnchainBroadcastRejection::Invalid),
    (
        "bad-txns-inputs-duplicate",
        OnchainBroadcastRejection::Invalid,
    ),
    ("bad-txns-vin-empty", OnchainBroadcastRejection::Invalid),
    ("bad-txns-vout-empty", OnchainBroadcastRejection::Invalid),
    (
        "bad-txns-premature-spend-of-coinbase",
        OnchainBroadcastRejection::Invalid,
    ),
    ("tx decode failed", OnchainBroadcastRejection::Invalid),
];

/// Reads a server's error reply to a broadcast. Only text this code knows decides; anything
/// else leaves the outcome unknown, so a transaction that may be in the network is kept.
pub(super) fn classify_broadcast_reply(text: &str) -> BroadcastReply {
    let text = text.to_lowercase();
    if ALREADY_KNOWN_REPLIES
        .iter()
        .any(|pattern| text.contains(pattern))
    {
        return BroadcastReply::Accepted;
    }
    // "non-mandatory-script-verify-flag" contains "mandatory-script-verify-flag", so the
    // list is in the order that reads it right.
    REJECTION_REPLIES
        .iter()
        .find(|(pattern, _)| text.contains(pattern))
        .map_or(BroadcastReply::Unknown, |(_, reason)| {
            BroadcastReply::Rejected(*reason)
        })
}

fn classify_broadcast_error(error: &electrum_client::Error) -> BroadcastReply {
    match error {
        electrum_client::Error::Protocol(reply) => classify_broadcast_reply(&reply_text(reply)),
        // A lost connection, a timeout, or an answer that is no txid and no error.
        _ => BroadcastReply::Unknown,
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
        client: BdkElectrumClient::new(BatchingClient::new(client)),
        url: url.to_string(),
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

/// Whether the connection is the reason, timeouts included.
pub(super) fn is_connection_error(error: &electrum_client::Error) -> bool {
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
    fn broadcast_replies_that_mean_the_node_has_it_are_accepted() {
        for text in [
            r#"{"code":-27,"message":"Transaction already in block chain"}"#,
            "sendrawtransaction RPC error: {\"code\":-27,\"message\":\"Transaction outputs already in utxo set\"}",
            "the transaction was rejected by network rules.\n\ntxn-already-in-mempool\n[0200]",
            "txn-already-known",
            "Transaction already in mempool",
        ] {
            assert_eq!(
                classify_broadcast_reply(text),
                BroadcastReply::Accepted,
                "{text}"
            );
        }
    }

    #[test]
    fn broadcast_replies_with_a_known_reason_are_rejections() {
        use OnchainBroadcastRejection::*;
        let cases = [
            ("min relay fee not met, 110 < 141", FeeTooLow),
            ("mempool min fee not met", FeeTooLow),
            (
                "insufficient fee, rejecting replacement abcd; new feerate 0.00001 BTC/kvB",
                FeeTooLow,
            ),
            ("txn-mempool-conflict", Conflict),
            ("bad-txns-inputs-missingorspent", MissingInputs),
            ("Missing inputs", MissingInputs),
            (
                "too-long-mempool-chain, too many unconfirmed ancestors [limit: 25]",
                TooLongMempoolChain,
            ),
            ("dust", Policy),
            (
                "non-mandatory-script-verify-flag (Signature must be zero)",
                Policy,
            ),
            (
                "mandatory-script-verify-flag-failed (Script failed an OP_EQUALVERIFY operation)",
                Invalid,
            ),
            ("non-final", Invalid),
            (
                "TX decode failed. Make sure the tx has at least one input.",
                Invalid,
            ),
            (
                "Fee exceeds maximum configured by user (e.g. -maxtxfee, maxfeerate)",
                Policy,
            ),
            // As electrs wraps bitcoind's reply.
            (
                "sendrawtransaction RPC error: {\"code\":-26,\"message\":\"txn-mempool-conflict\"}",
                Conflict,
            ),
        ];
        for (text, reason) in cases {
            assert_eq!(
                classify_broadcast_reply(text),
                BroadcastReply::Rejected(reason),
                "{text}"
            );
        }
    }

    #[test]
    fn broadcast_replies_this_code_cannot_read_leave_the_outcome_unknown() {
        for text in [
            "",
            "internal error",
            "server busy - request timed out",
            "excessive resource usage",
            "daemon error",
            "rejected",
            // Hex a server quotes cannot match a reason: every reason has a non-hex letter.
            "0200000001abcdef0123456789deadbeefcafebabe00000000ffffffff",
            "the transaction was rejected by network rules.\n\n\n[02000000deadbeef]",
        ] {
            assert_eq!(
                classify_broadcast_reply(text),
                BroadcastReply::Unknown,
                "{text}"
            );
        }
        for (pattern, _) in REJECTION_REPLIES {
            assert!(pattern.chars().any(|c| !c.is_ascii_hexdigit()), "{pattern}");
            assert_eq!(*pattern, pattern.to_lowercase());
        }
        for pattern in ALREADY_KNOWN_REPLIES {
            assert!(pattern.chars().any(|c| !c.is_ascii_hexdigit()));
            assert_eq!(*pattern, pattern.to_lowercase());
        }
    }

    #[test]
    fn broadcast_errors_without_a_server_answer_leave_the_outcome_unknown() {
        let errors = [
            io(ErrorKind::TimedOut),
            io(ErrorKind::BrokenPipe),
            electrum_client::Error::AllAttemptsErrored(vec![io(ErrorKind::ConnectionReset)]),
            electrum_client::Error::AllAttemptsErrored(Vec::new()),
            electrum_client::Error::InvalidResponse(serde_json::json!("ok")),
            electrum_client::Error::Message("txn-mempool-conflict".into()),
        ];
        for error in errors {
            assert_eq!(
                classify_broadcast_error(&error),
                BroadcastReply::Unknown,
                "{error:?}"
            );
        }
        let rejected = electrum_client::Error::Protocol(serde_json::json!({
            "code": 1,
            "message": "the transaction was rejected by network rules.\n\nmin relay fee not met, 100 < 141",
        }));
        assert_eq!(
            classify_broadcast_error(&rejected),
            BroadcastReply::Rejected(OnchainBroadcastRejection::FeeTooLow)
        );
        let known = electrum_client::Error::Protocol(serde_json::json!(
            "Transaction already in block chain"
        ));
        assert_eq!(classify_broadcast_error(&known), BroadcastReply::Accepted);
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

    /// What a send waits for before it fails with nothing handed over, against a server
    /// that takes connections and never answers. The numbers are in the comment on
    /// `live_source`.
    #[test]
    #[ignore = "takes 20 s: measures the timeouts of a server that never answers"]
    fn a_server_that_never_answers_fails_a_send_in_one_timeout() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("tcp://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                held.push(stream);
            }
        });
        // No kept connection: the wallet connects first.
        let started = std::time::Instant::now();
        let error = connect_electrum(&url, Network::Regtest).err().unwrap();
        let cold = started.elapsed();
        assert!(needs_reconnect(&error), "{error:?}");
        assert!(cold < ELECTRUM_TIMEOUT + Duration::from_secs(2), "{cold:?}");

        // A kept connection: the one opened for the broadcast gets no answer, and a
        // timeout is not tried again.
        let started = std::time::Instant::now();
        let error = connect_without_retries(&url)
            .map_err(|error| map_connect_error(&error))
            .and_then(|client| client.ping().map_err(|error| map_electrum_error(&error)))
            .unwrap_err();
        let kept = started.elapsed();
        assert_eq!(error, OnchainWalletError::Timeout);
        assert!(kept < ELECTRUM_TIMEOUT + Duration::from_secs(2), "{kept:?}");
        let _ = std::io::Write::write_fmt(
            &mut std::io::stderr(),
            format_args!("cold {cold:?}, kept {kept:?}\n"),
        );
    }

    /// A server that speaks enough Electrum to connect to, on a local port. It counts the
    /// broadcast requests it reads and what it does with each is up to `on_broadcast`:
    /// `None` closes the connection without an answer.
    fn fake_server(
        on_broadcast: impl Fn(usize) -> Option<serde_json::Value> + Send + Sync + 'static,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        fake_server_with(on_broadcast, || Some(serde_json::json!([])))
    }

    /// As [`fake_server`], with `on_history` answering each history request the same way.
    fn fake_server_with(
        on_broadcast: impl Fn(usize) -> Option<serde_json::Value> + Send + Sync + 'static,
        on_history: impl Fn() -> Option<serde_json::Value> + Send + Sync + 'static,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("tcp://{}", listener.local_addr().unwrap());
        let broadcasts = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&broadcasts);
        let on_broadcast = Arc::new(on_broadcast);
        let on_history = Arc::new(on_history);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let seen = Arc::clone(&seen);
                let on_broadcast = Arc::clone(&on_broadcast);
                let on_history = Arc::clone(&on_history);
                std::thread::spawn(move || {
                    let mut writer = stream.try_clone().unwrap();
                    for line in BufReader::new(stream).lines() {
                        let Ok(line) = line else { return };
                        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let result = match request["method"].as_str().unwrap() {
                            "server.version" => serde_json::json!(["fake", "1.4"]),
                            "blockchain.block.header" => {
                                serde_json::json!(bitcoin::consensus::encode::serialize_hex(
                                    &genesis_block(Network::Regtest).header
                                ))
                            }
                            "blockchain.transaction.broadcast" => {
                                let count = seen.fetch_add(1, Ordering::SeqCst) + 1;
                                match on_broadcast(count) {
                                    Some(reply) => reply,
                                    // The request arrived; the answer never leaves.
                                    None => return,
                                }
                            }
                            "blockchain.scripthash.get_history" => match on_history() {
                                Some(reply) => reply,
                                None => return,
                            },
                            _ => serde_json::Value::Null,
                        };
                        let reply = if result.get("error").is_some() {
                            serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "error": result["error"]})
                        } else {
                            serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
                        };
                        if writeln!(writer, "{reply}").is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (url, broadcasts)
    }

    fn some_transaction() -> Transaction {
        Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn::default()],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(1_000),
                script_pubkey: bitcoin::ScriptBuf::new(),
            }],
        }
    }

    #[test]
    fn a_broadcast_whose_answer_is_lost_is_sent_once_and_is_unknown() {
        use std::sync::atomic::Ordering;

        // The server reads the broadcast and drops the connection. A client that tried
        // again would reach the second answer, a refusal: "the inputs are spent", by the
        // first copy.
        let (url, broadcasts) = fake_server(|count| {
            (count > 1).then(|| {
                serde_json::json!({"error": {"code": 2, "message": "bad-txns-inputs-missingorspent"}})
            })
        });
        let source = connect_electrum(&url, Network::Regtest).unwrap();
        let tx = some_transaction();
        let first = source.open_broadcast().unwrap();
        // A second send checked its connection before the first one's answer was lost.
        let second = source.open_broadcast().unwrap();
        assert_eq!(first.broadcast(&tx), BroadcastReply::Unknown);
        assert_eq!(broadcasts.load(Ordering::SeqCst), 1);
        // It is handed over all the same, on its own connection, and gets its own answer.
        assert_eq!(
            second.broadcast(&tx),
            BroadcastReply::Rejected(OnchainBroadcastRejection::MissingInputs)
        );
        assert_eq!(broadcasts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_slow_broadcast_does_not_hold_up_another() {
        use std::sync::atomic::Ordering;

        // The first request waits for an answer that takes long; the second is answered.
        let txid = some_transaction().compute_txid().to_string();
        let (url, broadcasts) = fake_server(move |count| {
            if count == 1 {
                std::thread::sleep(Duration::from_secs(3));
            }
            Some(serde_json::json!(txid))
        });
        let source = connect_electrum(&url, Network::Regtest).unwrap();
        let slow = source.open_broadcast().unwrap();
        let slow = std::thread::spawn(move || slow.broadcast(&some_transaction()));
        while broadcasts.load(Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let started = std::time::Instant::now();
        let quick = source.open_broadcast().unwrap();
        assert_eq!(
            quick.broadcast(&some_transaction()),
            BroadcastReply::Accepted
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(slow.join().unwrap(), BroadcastReply::Accepted);
    }

    #[test]
    fn a_broadcast_the_server_answers_is_read_from_that_answer() {
        let txid = some_transaction().compute_txid().to_string();
        let (url, _) = fake_server(move |count| match count {
            1 => Some(serde_json::json!(txid)),
            _ => Some(serde_json::json!({"error": {"code": 2, "message": "dust"}})),
        });
        let source = connect_electrum(&url, Network::Regtest).unwrap();
        let answer = |tx: &Transaction| source.open_broadcast().unwrap().broadcast(tx);
        assert_eq!(answer(&some_transaction()), BroadcastReply::Accepted);
        assert_eq!(
            answer(&some_transaction()),
            BroadcastReply::Rejected(OnchainBroadcastRejection::Policy)
        );
    }

    #[test]
    fn a_transaction_is_looked_up_in_the_history_of_its_script() {
        let txid = some_transaction().compute_txid();
        let other = Txid::from_raw_hash(bitcoin::hashes::Hash::from_byte_array([9; 32]));
        let entry = |txid: Txid| serde_json::json!({"height": 0, "tx_hash": txid.to_string()});
        let long: Vec<serde_json::Value> =
            (0..=MAX_HISTORY_FOR_LOOKUP).map(|_| entry(other)).collect();
        let mut with_it = long.clone();
        with_it.push(entry(txid));
        let histories = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
            serde_json::json!([entry(other), entry(txid)]),
            serde_json::json!([entry(other)]),
            serde_json::json!([]),
            // Too long to say the transaction is missing, not to find it in.
            serde_json::Value::Array(long),
            serde_json::Value::Array(with_it),
            serde_json::json!({"error": {"code": 1, "message": "history too large"}}),
        ])));
        let (url, _) = fake_server_with(|_| None, {
            let histories = Arc::clone(&histories);
            move || histories.lock().unwrap().pop_front()
        });
        let source = connect_electrum(&url, Network::Regtest).unwrap();
        let script = bitcoin::ScriptBuf::new();
        let listed = || source.transaction_listed(txid, &script);
        assert_eq!(listed(), Ok(Some(true)));
        assert_eq!(listed(), Ok(Some(false)));
        assert_eq!(listed(), Ok(Some(false)));
        assert_eq!(listed(), Ok(None));
        assert_eq!(listed(), Ok(Some(true)));
        assert_eq!(listed(), Ok(None));
        // The connection is cut: an error, which ends a round of lookups.
        assert!(matches!(
            listed(),
            Err(OnchainWalletError::Connection { .. } | OnchainWalletError::Timeout)
        ));
    }
}
