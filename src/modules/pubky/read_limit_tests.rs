//! Tests for the time limit of the two file reads, through the exported calls,
//! against local stand-ins for the homeserver and the PKARR relay. The tests of
//! the other session reads use the stand-in homeserver too.
//!
//! An error at the limit alone would not show that the read stopped, so the
//! stand-ins report when the client closed each unanswered connection. They
//! speak HTTP/1.1, as the client has no HTTP/2.

// What the stand-ins saw is printed, for a run with `--nocapture`.
#![allow(clippy::print_stderr)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pubky::pkarr::{self, dns::rdata::SVCB, Cache, InMemoryCache, SignedPacket};
use pubky::{Capabilities, Capability, CookieSessionRecord};
use pubky_common::auth::grant_session_responses::{GrantSessionInfo, GrantSessionResponse};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use super::client::{has_session_slot, use_test_client};
use super::identity_tests::{grant_secret, CLIENT_CONFIG};
use super::{pubky_configure_client, PubkyClientConfig, PubkyError};
use crate::{fetch_pubky_file_bounded, pubky_session_get};

const CONTENT: &[u8] = b"file content";
/// Long enough to reach the homeserver, short enough to wait for.
const LIMIT: Duration = Duration::from_millis(500);
pub(super) const LIMIT_MS: Option<u64> = Some(500);
/// How long after the call the homeserver must have seen the connection end.
/// Well before pubky's own 5 seconds for `/info` and 30 for a request.
const CLOSED_BY: Duration = Duration::from_millis(2_000);
/// A read that is not held up ends well within this.
const PROMPT: Option<u64> = Some(3_000);
const INFO: &str = "GET /info";
const SESSION: &str = "GET /session";
pub(super) const GRANT_SESSION: &str = "POST /auth/grant/session";
/// Asks whether the bearer is still good.
pub(super) const GRANT_CHECK: &str = "GET /auth/grant/session";
const PRIVATE_FILE: &str = "GET /priv/file";
const PUBLIC_FILE: &str = "GET /pub/file";
pub(super) const FOLDER: &str = "GET /priv/folder/";

#[derive(Clone, Copy, Debug)]
pub(super) enum Answer {
    /// As without a script, to reach a later request of the same line.
    Usual,
    /// Never answer the TLS handshake.
    NoHandshake,
    /// Without the body's length: it ends with the connection.
    NoLength,
    /// Read the request and never answer.
    Silence,
    /// Answer with the start of the body and never send the rest.
    HalfABody,
    /// Send the body a byte at a time, without end.
    Trickle,
    /// As [`Answer::Trickle`], without announcing a length.
    Endless,
    Status(u16),
    /// Found, with this body.
    Body(&'static str),
    /// Found, with a body announced as this long and sent a byte at a time.
    Long(usize),
}

#[derive(Default)]
pub(super) struct Script {
    /// The answers the next requests get instead of the usual one, each for
    /// its request line without the query. [`Answer::NoHandshake`] takes the
    /// next connection.
    pub(super) next: Vec<(&'static str, Answer)>,
    /// The request lines, without the query.
    requests: Vec<String>,
    pub(super) folder: Folder,
    /// What [`FOLLOWS`] lists.
    follows: Folder,
    /// Whether the homeserver takes the owner of a folder in the path, as newer
    /// ones do, and not in the `pubky-host` header.
    pub(super) path_addressed: bool,
    /// Runs before the next answer for [`FOLDER`].
    pub(super) meanwhile: Option<Box<dyn FnOnce() + Send>>,
    /// The session of [`Homeserver::grant`].
    grant: Option<GrantSessionInfo>,
    /// How many bearers the grant got. Only the last one is good.
    bearers: usize,
}

impl Script {
    /// Whether a request carries the grant's last bearer.
    fn is_signed_in(&self, head: &str) -> bool {
        let bearer = format!("authorization: Bearer bearer-{}", self.bearers);
        self.bearers > 0 && head.lines().any(|line| line == bearer)
    }
}

/// What a folder of the homeserver lists.
#[derive(Default)]
pub(super) struct Folder {
    /// The entries in the homeserver's order, folders with their `/`. The
    /// folder is missing without any.
    pub(super) entries: Vec<String>,
    /// The most entries in a page, whatever the request asks for.
    pub(super) page: Option<usize>,
    pub(super) ignores_cursor: bool,
}

impl Folder {
    /// The answer for a request to list the folder at `path` with this query.
    fn list(&self, user: &pubky::PublicKey, path: &str, query: &str) -> (u16, Vec<u8>) {
        if self.entries.is_empty() {
            return (404, vec![]);
        }
        let query: HashMap<_, _> = url::form_urlencoded::parse(query.as_bytes()).collect();
        assert!(query.contains_key("shallow"));
        let folder = format!("pubky://{}{path}", user.z32());
        let after = query.get("cursor").filter(|_| !self.ignores_cursor);
        let after = after.map_or("", |cursor| cursor.strip_prefix(&folder).unwrap());
        let limit = query["limit"].parse().unwrap();
        let page: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| entry.as_str() > after)
            .take(self.page.unwrap_or(limit).min(limit))
            .map(|entry| format!("{folder}{entry}"))
            .collect();
        (200, page.join("\n").into_bytes())
    }
}

/// An unanswered connection that the client closed, as the server saw it.
#[derive(Debug)]
pub(super) struct Closed {
    line: String,
    /// When reading from the client ended.
    at: Instant,
    how: String,
    /// How long after that a write failed: the client takes no more bytes.
    refused_after: Duration,
    /// Body bytes the server had sent, or `None` when it sent no answer.
    body_sent: Option<usize>,
}

/// Wait until the client closes `stream`, sending `drip` every 50 ms and
/// adding it to `body_sent`.
async fn wait_for_close(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    line: &str,
    drip: &[u8],
    mut body_sent: Option<usize>,
) -> Closed {
    let mut received = [0; 1024];
    let how = loop {
        tokio::select! {
            read = stream.read(&mut received) => match read {
                Ok(0) => break "end of stream".to_string(),
                Ok(_) => {}
                Err(e) => break e.kind().to_string(),
            },
            _ = tokio::time::sleep(Duration::from_millis(50)), if !drip.is_empty() => {
                if let Err(e) = write(&mut stream, drip).await {
                    break e.kind().to_string();
                }
                body_sent = body_sent.map(|sent| sent + drip.len());
            }
        }
    };
    let at = Instant::now();
    // A closed read side alone could still take bytes.
    while write(&mut stream, b"x").await.is_ok() {
        assert!(at.elapsed() < CLOSED_BY, "{line}: still takes bytes");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Closed {
        line: line.to_string(),
        at,
        how,
        refused_after: at.elapsed(),
        body_sent,
    }
}

async fn write(stream: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> std::io::Result<()> {
    stream.write_all(bytes).await?;
    stream.flush().await
}

/// The request line and headers, or `None` when the client closed first.
pub(super) async fn request_head(stream: &mut (impl AsyncRead + Unpin)) -> Option<String> {
    let mut request = Vec::new();
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        if stream.read_buf(&mut request).await.unwrap_or(0) == 0 {
            return None;
        }
    }
    Some(String::from_utf8(request).unwrap())
}

fn request_line(head: &str) -> &str {
    head.lines().next().unwrap().trim_end_matches(" HTTP/1.1")
}

async fn serve(
    stream: TcpStream,
    tls: tokio_rustls::TlsAcceptor,
    script: Arc<Mutex<Script>>,
    user: pubky::PublicKey,
    closed: UnboundedSender<Closed>,
) {
    let no_handshake = {
        let mut script = script.lock().unwrap();
        matches!(script.next.first(), Some((_, Answer::NoHandshake)))
            .then(|| script.next.remove(0).0)
    };
    if let Some(line) = no_handshake {
        // The unread handshake bytes are read and dropped.
        let _ = closed.send(wait_for_close(stream, line, &[], None).await);
        return;
    }
    let mut stream = tls.accept(stream).await.unwrap();
    let Some(head) = request_head(&mut stream).await else {
        return;
    };
    let (line, query) = match request_line(&head).split_once('?') {
        Some((line, query)) => (line.to_string(), query.to_string()),
        None => (request_line(&head).to_string(), String::new()),
    };
    let owner = user.z32();
    let (line, in_path) = match line.strip_prefix(&format!("GET /storage/{owner}/")) {
        Some(path) => (format!("GET /{path}"), true),
        None => (line, false),
    };
    let in_header = head
        .lines()
        .any(|line| line == format!("pubky-host: {owner}"));
    let scripted = {
        let mut script = script.lock().unwrap();
        script.requests.push(line.clone());
        let at = script.next.iter().position(|(next, _)| *next == line);
        at.map(|at| script.next.remove(at).1)
    };
    let (mut status, mut body) = match line.as_str() {
        SESSION => {
            let root = Capabilities::from(vec![Capability::root()]);
            (200, CookieSessionRecord::new(&user, root, None).serialize())
        }
        GRANT_SESSION => {
            let mut script = script.lock().unwrap();
            script.bearers += 1;
            let session = script.grant.clone().unwrap();
            let token = format!("bearer-{}", script.bearers);
            let answer = GrantSessionResponse { token, session };
            (200, serde_json::to_vec(&answer).unwrap())
        }
        GRANT_CHECK => {
            let script = script.lock().unwrap();
            match &script.grant {
                Some(session) if script.is_signed_in(&head) => {
                    (200, serde_json::to_vec(session).unwrap())
                }
                _ => (401, vec![]),
            }
        }
        INFO if script.lock().unwrap().path_addressed => {
            (200, br#"{"features":["path-addressed-storage"]}"#.to_vec())
        }
        PRIVATE_FILE | PUBLIC_FILE => (200, CONTENT.to_vec()),
        FOLDER => {
            let mut script = script.lock().unwrap();
            if let Some(meanwhile) = script.meanwhile.take() {
                meanwhile();
            }
            let names_owner = if script.path_addressed {
                in_path
            } else {
                in_header
            };
            if !names_owner {
                (400, vec![])
            } else if script.is_signed_in(&head) {
                script.folder.list(&user, "/priv/folder/", &query)
            } else {
                (401, vec![])
            }
        }
        FOLLOWS => {
            let script = script.lock().unwrap();
            script
                .follows
                .list(&user, "/pub/pubky.app/follows/", &query)
        }
        _ => (404, vec![]),
    };
    let mut length = body.len();
    let mut drip: &[u8] = &[];
    let sent = match scripted {
        None | Some(Answer::Usual | Answer::NoLength) => length,
        Some(Answer::Silence | Answer::NoHandshake) => {
            let _ = closed.send(wait_for_close(stream, &line, &[], None).await);
            return;
        }
        Some(Answer::HalfABody) => length / 2,
        Some(Answer::Trickle) => {
            (length, drip) = (1_000_000, b"a");
            0
        }
        Some(Answer::Body(scripted)) => {
            (status, length, body) = (200, scripted.len(), scripted.into());
            length
        }
        Some(Answer::Long(announced)) => {
            (status, length, drip) = (200, announced, b"a");
            0
        }
        Some(Answer::Endless) => {
            (length, drip) = (1, b"a");
            0
        }
        Some(Answer::Status(scripted)) => {
            (status, length, body) = (scripted, 0, vec![]);
            0
        }
    };
    let size = match scripted {
        Some(Answer::NoLength | Answer::Endless) => String::new(),
        _ => format!("content-length: {length}\r\n"),
    };
    let mut reply = format!("HTTP/1.1 {status} X\r\n{size}connection: close\r\n\r\n").into_bytes();
    reply.extend_from_slice(&body[..sent]);
    if write(&mut stream, &reply).await.is_err() {
        // The client hung up on an answer that is too long for it.
        return;
    }
    if sent == length {
        let _ = stream.shutdown().await;
        // Closing with an unread request body would reset the connection.
        let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
    } else {
        let _ = closed.send(wait_for_close(stream, &line, drip, Some(sent)).await);
    }
}

pub(super) struct Homeserver {
    user: String,
    identity: pubky::Keypair,
    key: pubky::PublicKey,
    cache: Arc<InMemoryCache>,
    pub(super) script: Arc<Mutex<Script>>,
    pub(super) closed: UnboundedReceiver<Closed>,
}

impl Homeserver {
    /// Start a homeserver for one identity and point the shared client at it,
    /// found through a PKARR cache and no network. Hold [`CLIENT_CONFIG`].
    pub(super) async fn start(next: &[(&'static str, Answer)]) -> Self {
        let cache = Arc::new(InMemoryCache::new(10.try_into().unwrap()));
        let mut client = pubky::PubkyHttpClient::builder();
        client.pkarr(|pkarr| {
            pkarr
                .no_default_network()
                .bootstrap(&["127.0.0.1:1"])
                .cache(cache.clone())
        });
        client.request_timeout(Duration::from_secs(30));
        use_test_client(pubky::Pubky::with_client(client.build().unwrap()));

        let homeserver = Self::start_for(pubky::Keypair::random(), cache, next).await;
        homeserver.name_it()();
        homeserver
    }

    /// Another homeserver for the same identity, whose record doesn't name it.
    pub(super) async fn start_another(&self) -> Self {
        Self::start_for(self.identity.clone(), self.cache.clone(), &[]).await
    }

    /// Makes the identity's cached record name this homeserver.
    pub(super) fn name_it(&self) -> impl FnOnce() + Send + 'static {
        let (identity, cache) = (self.identity.clone(), self.cache.clone());
        let host = self.key.z32();
        move || {
            let record = SignedPacket::builder()
                .https(
                    "_pubky".try_into().unwrap(),
                    SVCB::new(0, host.as_str().try_into().unwrap()),
                    3600,
                )
                .sign(&pkarr::Keypair::from_secret_key(&identity.secret()))
                .unwrap();
            cache.put(&record.public_key().into(), &record);
        }
    }

    async fn start_for(
        identity: pubky::Keypair,
        cache: Arc<InMemoryCache>,
        next: &[(&'static str, Answer)],
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let homeserver = pkarr::Keypair::random();
        let mut endpoint = SVCB::new(1, ".".try_into().unwrap());
        endpoint.set_port(address.port());
        let homeserver_record = SignedPacket::builder()
            .https(".".try_into().unwrap(), endpoint, 3600)
            .address(".".try_into().unwrap(), address.ip(), 3600)
            .sign(&homeserver)
            .unwrap();
        let host = homeserver.public_key().to_string();
        cache.put(&homeserver_record.public_key().into(), &homeserver_record);

        let script = Arc::new(Mutex::new(Script {
            next: next.to_vec(),
            ..Script::default()
        }));
        let (closed_sender, closed) = unbounded_channel();
        let user = identity.public_key();
        let tls =
            tokio_rustls::TlsAcceptor::from(Arc::new(homeserver.to_rpk_rustls_server_config()));
        let (state, record_of) = (script.clone(), user.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                // Unanswered connections stay open beside new ones.
                tokio::spawn(serve(
                    stream,
                    tls.clone(),
                    state.clone(),
                    record_of.clone(),
                    closed_sender.clone(),
                ));
            }
        });
        Self {
            user: user.z32(),
            identity,
            key: pubky::PublicKey::try_from_z32(&host).unwrap(),
            cache,
            script,
            closed,
        }
    }

    fn uri(&self) -> String {
        format!("pubky://{}/pub/file", self.user)
    }

    pub(super) fn secret(&self) -> String {
        format!("{}:cookie", self.user)
    }

    /// The secret of a grant session whose bearer is always due for renewal.
    pub(super) fn grant(&self) -> String {
        let secret = grant_secret(&self.identity, &self.key, u64::MAX);
        let claims = pubky::GrantClaims::decode(secret.split(':').nth(3).unwrap()).unwrap();
        self.script.lock().unwrap().grant = Some(GrantSessionInfo {
            homeserver: self.key.clone(),
            pubky: claims.iss,
            client_id: claims.client_id,
            capabilities: claims.caps,
            grant_id: claims.jti,
            token_expires_at: 0,
            grant_expires_at: claims.exp,
            created_at: 0,
        });
        secret
    }

    pub(super) fn requests(&self) -> Vec<String> {
        self.script.lock().unwrap().requests.clone()
    }

    pub(super) fn count(&self, line: &str) -> usize {
        self.requests().iter().filter(|r| *r == line).count()
    }

    async fn read(&self, timeout_ms: Option<u64>) -> Result<Option<Vec<u8>>, PubkyError> {
        // Room for the body [`Answer::Trickle`] announces.
        fetch_pubky_file_bounded(self.uri(), 2_000_000, timeout_ms).await
    }

    async fn session_read(&self, timeout_ms: Option<u64>) -> Result<Option<Vec<u8>>, PubkyError> {
        pubky_session_get(self.secret(), "/priv/file".into(), 64, timeout_ms).await
    }
}

/// Wait for the server to report the connection of `line` closed, and check
/// that the client closed it at the limit of the call made at `called`.
pub(super) async fn assert_closed_at_limit(
    closed: &mut UnboundedReceiver<Closed>,
    called: Instant,
    line: &str,
    case: &str,
) {
    let closed = tokio::time::timeout(CLOSED_BY, closed.recv())
        .await
        .expect("connection left open")
        .unwrap();
    assert_eq!(closed.line, line);
    let after = closed.at.duration_since(called);
    eprintln!(
        "server: {case}: limit {} ms, {} after {} ms, writes refused {} ms later, {}",
        LIMIT.as_millis(),
        closed.how,
        after.as_millis(),
        closed.refused_after.as_millis(),
        sent(closed.body_sent)
    );
    assert!(after >= LIMIT && after < CLOSED_BY, "{case}: {after:?}");
}

fn sent(body_sent: Option<usize>) -> String {
    match body_sent {
        Some(bytes) => format!("answer headers and {bytes} body bytes sent"),
        None => "no answer sent".to_string(),
    }
}

pub(super) async fn default_client() {
    pubky_configure_client(PubkyClientConfig::default())
        .await
        .unwrap();
}

#[track_caller]
pub(super) fn assert_over_limit<T: std::fmt::Debug>(result: Result<T, PubkyError>) {
    assert!(
        matches!(&result, Err(PubkyError::Transport { reason })
            if reason == "Pubky read exceeded its time limit of 500 ms"),
        "{result:?}"
    );
}

/// Where a public read is left without an answer: the connection, `/info`, the
/// request, and the body, stalled or slow.
const PUBLIC_STALLS: [(&str, Answer); 5] = [
    (INFO, Answer::NoHandshake),
    (INFO, Answer::Silence),
    (PUBLIC_FILE, Answer::Silence),
    (PUBLIC_FILE, Answer::HalfABody),
    (PUBLIC_FILE, Answer::Trickle),
];

/// The same for a session read, which restores its session first.
const SESSION_STALLS: [(&str, Answer); 4] = [
    (SESSION, Answer::Silence),
    (INFO, Answer::Silence),
    (PRIVATE_FILE, Answer::Silence),
    (PRIVATE_FILE, Answer::HalfABody),
];

#[tokio::test]
async fn a_read_ends_at_its_limit_and_holds_up_no_later_read() {
    let _client = CLIENT_CONFIG.lock().await;
    for (line, answer) in PUBLIC_STALLS {
        let mut homeserver = Homeserver::start(&[(line, answer)]).await;
        let case = format!("{line}, {answer:?}");
        let called = Instant::now();
        assert_over_limit(homeserver.read(LIMIT_MS).await);
        assert_closed_at_limit(&mut homeserver.closed, called, line, &case).await;
        // A read stopped before its file request never sends it.
        assert_eq!(homeserver.count(PUBLIC_FILE), usize::from(line != INFO));

        // The per-host locks are free.
        let called = Instant::now();
        assert_eq!(homeserver.read(PROMPT).await.unwrap().unwrap(), CONTENT);
        eprintln!(
            "server: {case}: next read done in {} ms",
            called.elapsed().as_millis()
        );
    }
    default_client().await;
}

#[tokio::test]
async fn a_read_without_a_limit_keeps_its_connection() {
    let _client = CLIENT_CONFIG.lock().await;
    for (line, answer) in PUBLIC_STALLS {
        let mut homeserver = Homeserver::start(&[(line, answer)]).await;
        let called = Instant::now();
        let read = tokio::spawn(fetch_pubky_file_bounded(homeserver.uri(), 2_000_000, None));
        let still_open = tokio::time::timeout(LIMIT * 2, homeserver.closed.recv()).await;
        assert!(still_open.is_err(), "{line}, {answer:?}: {still_open:?}");
        assert!(!read.is_finished(), "{line}, {answer:?}");
        eprintln!(
            "server: {line}, {answer:?}, no limit: open after {} ms",
            (LIMIT * 2).as_millis()
        );
        // Dropping the call stops it, as a cancelled Kotlin coroutine does.
        read.abort();
        let closed = tokio::time::timeout(CLOSED_BY, homeserver.closed.recv()).await;
        let closed = closed.expect("connection left open").unwrap();
        eprintln!(
            "server: {line}, {answer:?}, no limit: {} after {} ms, once the call was dropped, {}",
            closed.how,
            closed.at.duration_since(called).as_millis(),
            sent(closed.body_sent)
        );
    }
    default_client().await;
}

#[tokio::test]
async fn a_session_read_ends_at_its_limit_and_holds_up_no_later_read() {
    let _client = CLIENT_CONFIG.lock().await;
    for (line, answer) in SESSION_STALLS {
        let mut homeserver = Homeserver::start(&[(line, answer)]).await;
        let case = format!("session read, {line}, {answer:?}");
        let called = Instant::now();
        assert_over_limit(homeserver.session_read(LIMIT_MS).await);
        assert_closed_at_limit(&mut homeserver.closed, called, line, &case).await;
        let restoring = line == SESSION;
        let asked_for_file = usize::from(line == PRIVATE_FILE);
        assert_eq!(homeserver.count(PRIVATE_FILE), asked_for_file);
        // Only a restored session is kept. `/info` comes after the restore.
        let restored = has_session_slot(&homeserver.secret());
        assert_eq!(restored, !restoring, "{case}");

        assert_eq!(
            homeserver.session_read(PROMPT).await.unwrap().unwrap(),
            CONTENT
        );
        assert_eq!(
            homeserver.count(SESSION),
            if restoring { 2 } else { 1 },
            "{case}"
        );
    }
    default_client().await;
}

#[tokio::test]
async fn the_limit_covers_a_session_reads_second_try() {
    let _client = CLIENT_CONFIG.lock().await;
    let mut homeserver = Homeserver::start(&[]).await;
    homeserver.session_read(PROMPT).await.unwrap();
    // The homeserver drops the session, and restoring it again gets no answer.
    homeserver.script.lock().unwrap().next = vec![
        (PRIVATE_FILE, Answer::Status(401)),
        (SESSION, Answer::Status(401)),
        (SESSION, Answer::Silence),
    ];

    let called = Instant::now();
    assert_over_limit(homeserver.session_read(LIMIT_MS).await);
    assert_closed_at_limit(&mut homeserver.closed, called, SESSION, "second restore").await;
    assert_eq!(homeserver.count(SESSION), 3);
    assert!(!has_session_slot(&homeserver.secret()));

    assert_eq!(
        homeserver.session_read(PROMPT).await.unwrap().unwrap(),
        CONTENT
    );
    default_client().await;
}

#[tokio::test]
async fn a_read_ends_at_its_limit_during_the_address_look_up() {
    let _client = CLIENT_CONFIG.lock().await;
    // A PKARR relay that never answers.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = format!("http://{}", listener.local_addr().unwrap());
    let (asked_sender, mut asked) = unbounded_channel();
    let (closed_sender, mut closed) = unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (asked, closed) = (asked_sender.clone(), closed_sender.clone());
            tokio::spawn(async move {
                if let Some(head) = request_head(&mut stream).await {
                    let line = request_line(&head).to_string();
                    let _ = asked.send(line.clone());
                    let _ = closed.send(wait_for_close(stream, &line, &[], None).await);
                }
            });
        }
    });
    let mut client = pubky::PubkyHttpClient::builder();
    client.pkarr(|pkarr| {
        pkarr
            .no_default_network()
            .relays(&[relay.as_str()])
            .unwrap()
    });
    use_test_client(pubky::Pubky::with_client(client.build().unwrap()));
    let user = pubky::Keypair::random().public_key().z32();
    let secret = format!("{user}:cookie");
    let asks_for_user = format!("GET /{user}");

    for read in ["public", "public again", "session"] {
        let called = Instant::now();
        assert_over_limit(if read == "session" {
            pubky_session_get(secret.clone(), "/priv/file".into(), 64, LIMIT_MS).await
        } else {
            fetch_pubky_file_bounded(format!("pubky://{user}/pub/file"), 64, LIMIT_MS).await
        });
        // Each call asks the relay anew: none waits for the one stopped before.
        let line = asked.try_recv().unwrap();
        assert!(line.starts_with(&asks_for_user), "{line}");
        let case = format!("relay look-up, {read}");
        assert_closed_at_limit(&mut closed, called, &line, &case).await;
        assert!(asked.try_recv().is_err());
    }
    assert!(!has_session_slot(&secret));
    default_client().await;
}

#[tokio::test]
async fn the_read_is_dropped_before_the_caller_hears_of_the_limit() {
    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let dropped = Arc::new(AtomicBool::new(false));
    let guard = Guard(dropped.clone());

    let result = crate::read_pubky_within::<(), _>(Some(100), async move {
        let _guard = guard;
        std::future::pending().await
    })
    .await;

    assert!(matches!(result, Err(PubkyError::Transport { .. })));
    assert!(dropped.load(Ordering::SeqCst));
}

/// The read of a swap provider's records, which took a body of any size into memory. It is
/// refused while the homeserver still sends, so it can't have waited for the end.
#[tokio::test]
async fn a_public_record_over_its_size_limit_is_not_read_to_its_end() {
    let _client = CLIENT_CONFIG.lock().await;
    // With the body's length announced, and without it.
    for (whole, unending) in [
        (Answer::Usual, Answer::Trickle),
        (Answer::NoLength, Answer::Endless),
    ] {
        let homeserver = Homeserver::start(&[(PUBLIC_FILE, whole), (PUBLIC_FILE, unending)]).await;
        let read = || super::fetch_public_file_if_any(&homeserver.user, "/pub/file", CONTENT.len());
        assert_eq!(read().await.unwrap().unwrap(), CONTENT);
        let refused = tokio::time::timeout(Duration::from_secs(5), read())
            .await
            .expect("still reading");
        assert!(
            matches!(refused, Err(PubkyError::InvalidInput { .. })),
            "{unending:?}: {refused:?}"
        );
    }
    default_client().await;
}

const PROFILE: &str = "GET /pub/pubky.app/profile.json";
const FOLLOWS: &str = "GET /pub/pubky.app/follows/";

/// The calls that read a whole answer whatever its size. They refuse a body
/// that is a byte too long instead of waiting for all of it.
#[tokio::test]
async fn the_calls_without_a_size_argument_refuse_a_body_that_is_too_long() {
    let _client = CLIENT_CONFIG.lock().await;
    for (line, most) in [
        (PUBLIC_FILE, 100 * 1024 * 1024),
        (PROFILE, 256 * 1024),
        (FOLLOWS, 1_000 * 4_096),
    ] {
        let homeserver = Homeserver::start(&[(line, Answer::Long(most + 1))]).await;
        let user = homeserver.user.clone();
        let read = async {
            match line {
                PUBLIC_FILE => super::fetch_pubky_file(homeserver.uri()).await.map(drop),
                PROFILE => super::fetch_pubky_profile(user).await.map(drop),
                _ => super::fetch_pubky_contacts(user).await.map(drop),
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(5), read)
            .await
            .expect("still reading");
        assert!(
            matches!(&result, Err(PubkyError::FetchFailed { reason })
                if reason.ends_with(&format!("response exceeds {most} bytes"))),
            "{line}: {result:?}"
        );
    }
    default_client().await;
}

/// A blob larger than the bounded read takes, which pubky.app allows.
#[tokio::test]
async fn a_large_public_file_is_read_whole() {
    let _client = CLIENT_CONFIG.lock().await;
    let blob: &str = "a".repeat(6 * 1024 * 1024).leak();
    let answers = [(PUBLIC_FILE, Answer::Body(blob)); 2];
    let homeserver = Homeserver::start(&answers).await;
    let bytes = super::fetch_pubky_file(homeserver.uri()).await.unwrap();
    assert!(bytes == blob.as_bytes());
    let text = super::fetch_pubky_file_string(homeserver.uri()).await;
    assert!(text.unwrap() == blob);
    default_client().await;
}

#[tokio::test]
async fn contacts_are_the_keys_in_the_follows_folder() {
    let _client = CLIENT_CONFIG.lock().await;
    let homeserver = Homeserver::start(&[]).await;
    assert!(super::fetch_pubky_contacts(homeserver.user.clone())
        .await
        .unwrap()
        .is_empty());

    let folder = format!("pubky://{}/pub/pubky.app/follows/", homeserver.user);
    let keys = [(); 2].map(|()| pubky::Keypair::random().public_key().z32());
    let listing = format!("{folder}{}\n{folder}{}\n{folder}old/\n", keys[0], keys[1]);
    homeserver.script.lock().unwrap().next = vec![(FOLLOWS, Answer::Body(listing.leak()))];
    assert_eq!(
        super::fetch_pubky_contacts(homeserver.user.clone())
            .await
            .unwrap(),
        keys
    );
    default_client().await;
}

/// A longer list takes several pages, and a homeserver may give fewer entries
/// than asked before the list ends. Past the limits it is an error, not a list
/// that is cut short.
#[tokio::test]
async fn contacts_are_read_from_every_page_or_refused() {
    let _client = CLIENT_CONFIG.lock().await;
    let homeserver = Homeserver::start(&[]).await;
    for (follows, page, refusal) in [
        (1_001, None, None),
        (7, Some(3), None),
        (10_000, None, None),
        (10_001, None, Some("more than 10000 entries")),
        (101, Some(1), Some("listing exceeded 100 pages")),
    ] {
        let keys: Vec<_> = (0..follows).map(|key| format!("{key:05}")).collect();
        homeserver.script.lock().unwrap().follows = Folder {
            entries: keys.clone(),
            page,
            ..Folder::default()
        };
        let read = super::fetch_pubky_contacts(homeserver.user.clone()).await;
        match refusal {
            None => assert!(read.unwrap() == keys, "{follows} follows"),
            Some(refusal) => assert!(
                matches!(&read, Err(PubkyError::FetchFailed { reason }) if reason.contains(refusal)),
                "{follows} follows: {:?}",
                read.map(|keys| keys.len())
            ),
        }
    }
    default_client().await;
}

/// Counts the tasks of the shared runtime, which every other test uses too, so
/// run it alone: `cargo test --lib -- --ignored --exact <this test's path>`.
/// The stand-in's own tasks run on the test's runtime and are not counted.
#[tokio::test]
#[ignore = "counts every task of the shared runtime, so it runs alone"]
async fn a_read_over_its_limit_leaves_no_task() {
    let _client = CLIENT_CONFIG.lock().await;
    let tasks = || {
        crate::ffi_guard::runtime()
            .unwrap()
            .metrics()
            .num_alive_tasks()
    };
    let cases = PUBLIC_STALLS
        .iter()
        .map(|stall| (false, *stall))
        .chain(SESSION_STALLS.iter().map(|stall| (true, *stall)));
    for (session, (line, answer)) in cases {
        let homeserver = Homeserver::start(&[(line, answer)]).await;
        assert_eq!(tasks(), 0);
        assert_over_limit(if session {
            homeserver.session_read(LIMIT_MS).await
        } else {
            homeserver.read(LIMIT_MS).await
        });
        let returned = Instant::now();
        while tasks() > 0 {
            assert!(
                returned.elapsed() < LIMIT,
                "{line}, {answer:?}: {}",
                tasks()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        eprintln!(
            "tasks: session read {session}, {line}, {answer:?}: none {} ms after the error",
            returned.elapsed().as_millis()
        );
    }
    default_client().await;
}

#[tokio::test]
async fn a_read_within_its_limit_or_without_one_is_unchanged() {
    let _client = CLIENT_CONFIG.lock().await;
    let homeserver = Homeserver::start(&[]).await;
    for timeout_ms in [None, PROMPT, Some(u64::MAX)] {
        assert_eq!(homeserver.read(timeout_ms).await.unwrap().unwrap(), CONTENT);
        assert_eq!(
            homeserver.session_read(timeout_ms).await.unwrap().unwrap(),
            CONTENT
        );
        let missing = format!("pubky://{}/pub/missing", homeserver.user);
        assert_eq!(
            fetch_pubky_file_bounded(missing, 64, timeout_ms)
                .await
                .unwrap(),
            None
        );
        assert!(matches!(
            fetch_pubky_file_bounded(homeserver.uri(), 1, timeout_ms).await,
            Err(PubkyError::InvalidInput { .. })
        ));
    }
    default_client().await;
}

#[tokio::test]
async fn a_read_refuses_a_zero_limit() {
    let uri = format!("pubky://{}/pub/file", pubky::Keypair::random().public_key());
    for result in [
        fetch_pubky_file_bounded(uri, 64, Some(0)).await,
        pubky_session_get("secret".into(), "/pub/file".into(), 64, Some(0)).await,
    ] {
        assert!(
            matches!(result, Err(PubkyError::InvalidInput { .. })),
            "{result:?}"
        );
    }
}
