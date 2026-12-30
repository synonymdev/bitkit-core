//! Tests for the first profile save after a sign-up, through the exported calls,
//! against local stand-ins for the PKARR relay, the auth relay and the
//! homeserver.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pubky::pkarr::{self, dns::rdata::SVCB, Cache, InMemoryCache, SignedPacket};
use pubky_common::auth::grant_session_responses::{GrantSessionInfo, GrantSessionResponse};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

use super::client::use_test_client_with_auth_relay;
use super::identity_tests::CLIENT_CONFIG;
use super::read_limit_tests::default_client;
use super::shop_tests::read_request;
use super::PubkyError;
use crate::{
    pubky_app_profile_session_capabilities, pubky_grant_sign_in, pubky_grant_sign_up,
    pubky_revoke_grant_session, pubky_session_delete, pubky_session_put, publish_pubky_profile,
    PubkyGrantSession, PubkyProfileSnapshot, PubkyProfileUpdate,
};

const CLIENT_ID: &str = "bitkit.to";
const PROFILE: &str = "/pub/social/v1/profile.json";
const OLD_LAYOUT_PROFILE: &str = "/pub/pubky.app/profile.json";
const FOLLOW: &str = "/pub/pubky.app/follows/someone";
const SIGN_UP: &str = "POST /auth/grant/signup";
const SESSION: &str = "POST /auth/grant/session";
const WRITE: &str = "PUT /pub/social/v1/profile.json";
const OLD_LAYOUT_LIST: &str = "GET /pub/pubky.app/";
/// How a save that trusts no sign-up starts, and how one that does starts.
const FLAG_READ: &str = "GET /priv/social/v1/_migrated.json";
const LOCK: &str = "LOCK /pub/social/v1/profile.json";
const UNLOCK: &str = "UNLOCK /pub/social/v1/profile.json";
const READ: &str = "GET /pub/social/v1/profile.json";
const OLD_LAYOUT_LOCK: &str = "LOCK /pub/pubky.app/profile.json";

/// A first save that trusts the sign-up. It reads the profile and lists the
/// pubky.app folder at once, so these two are in [`sorted_reads`] order.
const SHORT_WAY: [&str; 5] = [
    "LOCK /pub/social/v1/profile.json",
    OLD_LAYOUT_LIST,
    "GET /pub/social/v1/profile.json",
    WRITE,
    "UNLOCK /pub/social/v1/profile.json",
];

/// The first save of an account that nothing is known about.
const FULL_WAY: [&str; 13] = [
    "GET /priv/social/v1/_migrated.json",
    "HEAD /pub/social/v1/profile.json",
    "GET /pub/pubky.app/",
    "GET /pub/social/v1/profile.json",
    OLD_LAYOUT_LOCK,
    "LOCK /pub/social/v1/profile.json",
    "GET /priv/social/v1/_migrated.json",
    "HEAD /pub/social/v1/profile.json",
    "GET /pub/pubky.app/",
    "GET /pub/social/v1/profile.json",
    WRITE,
    "UNLOCK /pub/social/v1/profile.json",
    "UNLOCK /pub/pubky.app/profile.json",
];

#[derive(Default)]
pub(super) struct State {
    /// What the homeserver was asked, without queries and `GET /info`.
    requests: Vec<String>,
    files: BTreeMap<String, Vec<u8>>,
    /// The identity whose files these are, as listings name it.
    owner: String,
    /// The latest session's grant, and those signed out.
    grant: String,
    revoked: HashSet<String>,
    has_account: bool,
    /// Each makes one request of this line fail with nothing done.
    refuse: Vec<&'static str>,
    /// The next release happens, and its answer is an error.
    loses_release_answer: bool,
    /// The paths under a lock.
    locked: HashSet<String>,
    pub(super) records: BTreeMap<String, Vec<u8>>,
    approvals: BTreeMap<String, Vec<u8>>,
    /// The query of each look at a record.
    pub(super) looks: Vec<String>,
    /// Each look waits for a permit of this.
    pub(super) held_looks: Option<Arc<Semaphore>>,
    /// Each look is answered with an error.
    pub(super) failing_looks: bool,
    /// Answers the looks in the network in place of the records, as a status
    /// and a body.
    pub(super) network_looks: Option<(u16, Vec<u8>)>,
    /// How many connections the relays took.
    pub(super) relayed: usize,
}

struct Answer {
    status: u16,
    headers: &'static str,
    body: Vec<u8>,
}

impl Answer {
    fn status(status: u16) -> Self {
        Self::body(status, Vec::new())
    }

    fn body(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: "",
            body,
        }
    }
}

/// The relays, which share a server.
fn relays(state: &mut State, method: &str, path: &str, query: &str, body: Vec<u8>) -> Answer {
    if let Some(channel) = path.strip_prefix("/inbox/") {
        return match method {
            "POST" => {
                state.approvals.insert(channel.to_string(), body);
                Answer::status(200)
            }
            "GET" => match state.approvals.get(channel) {
                Some(message) => Answer::body(200, message.clone()),
                None => Answer::status(408),
            },
            _ => Answer::status(200),
        };
    }
    match method {
        "PUT" => {
            state.records.insert(path.to_string(), body);
            Answer::status(204)
        }
        _ => {
            state.looks.push(query.to_string());
            if let Some((status, body)) = &state.network_looks {
                if query == "policy=NetworkOnly" {
                    return Answer::body(*status, body.clone());
                }
            }
            match state.records.get(path) {
                _ if state.failing_looks => Answer::status(500),
                Some(record) => Answer::body(200, record.clone()),
                None => Answer::status(404),
            }
        }
    }
}

fn homeserver(
    state: &mut State,
    homeserver: &pubky::PublicKey,
    method: &str,
    path: &str,
    body: Vec<u8>,
) -> Answer {
    // Storage paths may carry the owner in front.
    let path = match path.strip_prefix("/storage/") {
        Some(owned) => &owned[owned.find('/').unwrap()..],
        None => path,
    };
    if (method, path) == ("GET", "/info") {
        let features = br#"{"features":["path-addressed-storage"]}"#;
        return Answer::body(200, features.to_vec());
    }
    let line = format!("{method} {path}");
    state.requests.push(line.clone());
    if let Some(refused) = state.refuse.iter().position(|refused| *refused == line) {
        state.refuse.remove(refused);
        return Answer::status(500);
    }
    match (method, path) {
        ("POST", "/auth/grant/signup") => match std::mem::replace(&mut state.has_account, true) {
            true => Answer::status(409),
            false => Answer::status(204),
        },
        ("POST", "/auth/grant/session") => {
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let claims = pubky::GrantClaims::decode(request["grant"].as_str().unwrap()).unwrap();
            state.grant = claims.jti.to_string();
            if state.revoked.contains(&state.grant) {
                return Answer::body(401, b"Grant has been revoked".to_vec());
            }
            let session = GrantSessionInfo {
                homeserver: homeserver.clone(),
                pubky: claims.iss,
                client_id: claims.client_id,
                capabilities: claims.caps,
                grant_id: claims.jti,
                token_expires_at: claims.exp,
                grant_expires_at: claims.exp,
                created_at: 0,
            };
            let token = "bearer".to_string();
            let answer = GrantSessionResponse { token, session };
            Answer::body(200, serde_json::to_vec(&answer).unwrap())
        }
        ("DELETE", "/auth/grant/session") => {
            state.revoked.insert(state.grant.clone());
            Answer::status(204)
        }
        ("LOCK", _) => match state.locked.insert(path.to_string()) {
            true => Answer {
                status: 200,
                headers: "lock-token: <opaquelocktoken:1>\r\ntimeout: Second-60\r\n",
                body: Vec::new(),
            },
            false => Answer::status(423),
        },
        ("UNLOCK", _) => match state.locked.remove(path) {
            true if std::mem::take(&mut state.loses_release_answer) => Answer::status(500),
            true => Answer::status(204),
            false => Answer::status(409),
        },
        ("PUT", _) => {
            state.files.insert(path.to_string(), body);
            Answer::status(201)
        }
        ("DELETE", _) => {
            state.files.remove(path);
            Answer::status(204)
        }
        // A folder: the client asks for one entry only.
        _ if path.ends_with('/') => match state.files.keys().find(|file| file.starts_with(path)) {
            Some(file) => Answer::body(200, format!("pubky://{}{file}", state.owner).into_bytes()),
            None => Answer::status(404),
        },
        _ => match state.files.get(path) {
            Some(file) => Answer::body(200, file.clone()),
            None => Answer::status(404),
        },
    }
}

async fn serve(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    held: Option<Arc<Semaphore>>,
    answer: impl FnOnce(&str, &str, &str, Vec<u8>) -> Answer,
) {
    let (head, body) = read_request(&mut stream).await;
    let mut line = head.lines().next().unwrap().split(' ');
    let method = line.next().unwrap();
    let target = line.next().unwrap();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if let Some(held) = held.filter(|_| method == "GET" && !path.starts_with("/inbox/")) {
        held.acquire().await.unwrap().forget();
    }
    let answer = answer(method, path, query, body);
    let mut reply = format!(
        "HTTP/1.1 {} X\r\ncontent-length: {}\r\nconnection: close\r\n{}\r\n",
        answer.status,
        answer.body.len(),
        answer.headers,
    )
    .into_bytes();
    if method != "HEAD" {
        reply.extend_from_slice(&answer.body);
    }
    let _ = stream.write_all(&reply).await;
    let _ = stream.shutdown().await;
}

/// One identity's world: no record and no account yet, unless a test says so.
pub(super) struct World {
    pub(super) user: pubky::Keypair,
    pub(super) homeserver: pubky::PublicKey,
    client: pubky::Pubky,
    auth_relay: url::Url,
    pub(super) state: Arc<Mutex<State>>,
}

impl World {
    /// Start the stand-ins and point the shared client at them. Hold
    /// [`CLIENT_CONFIG`].
    pub(super) async fn start() -> Self {
        let state = Arc::new(Mutex::new(State::default()));

        let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_url = format!("http://{}", relay.local_addr().unwrap());
        let relayed = state.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = relay.accept().await {
                let state = relayed.clone();
                let held = {
                    let mut state = state.lock().unwrap();
                    state.relayed += 1;
                    state.held_looks.clone()
                };
                tokio::spawn(serve(stream, held, move |method, path, query, body| {
                    relays(&mut state.lock().unwrap(), method, path, query, body)
                }));
            }
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let keypair = pkarr::Keypair::random();
        let mut endpoint = SVCB::new(1, ".".try_into().unwrap());
        endpoint.set_port(address.port());
        let record = SignedPacket::builder()
            .https(".".try_into().unwrap(), endpoint, 3600)
            .address(".".try_into().unwrap(), address.ip(), 3600)
            .sign(&keypair)
            .unwrap();
        let cache = Arc::new(InMemoryCache::new(10.try_into().unwrap()));
        cache.put(&record.public_key().into(), &record);
        let key = pubky::PublicKey::try_from_z32(&keypair.public_key().to_string()).unwrap();
        let tls = tokio_rustls::TlsAcceptor::from(Arc::new(keypair.to_rpk_rustls_server_config()));
        let (served, served_key) = (state.clone(), key.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (tls, state, key) = (tls.clone(), served.clone(), served_key.clone());
                tokio::spawn(async move {
                    let stream = tls.accept(stream).await.unwrap();
                    serve(stream, None, move |method, path, _, body| {
                        homeserver(&mut state.lock().unwrap(), &key, method, path, body)
                    })
                    .await;
                });
            }
        });

        let mut client = pubky::PubkyHttpClient::builder();
        client.pkarr(|pkarr| {
            pkarr
                .no_default_network()
                .relays(&[relay_url.as_str()])
                .unwrap()
                .cache(cache)
                // A held look stays held for as long as a test needs.
                .relay_request_timeout(Duration::from_secs(60))
        });
        let user = pubky::Keypair::random();
        state.lock().unwrap().owner = user.public_key().z32();
        let world = Self {
            user,
            homeserver: key,
            client: pubky::Pubky::with_client(client.build().unwrap()),
            auth_relay: format!("{relay_url}/inbox/").parse().unwrap(),
            state,
        };
        world.change_client();
        world
    }

    pub(super) fn change_client(&self) {
        use_test_client_with_auth_relay(self.client.clone(), Some(self.auth_relay.clone()));
    }

    pub(super) async fn sign_up(&self) -> Result<PubkyGrantSession, PubkyError> {
        pubky_grant_sign_up(
            hex::encode(self.user.secret()),
            self.homeserver.z32(),
            None,
            CLIENT_ID.into(),
            pubky_app_profile_session_capabilities(),
        )
        .await
    }

    /// Sign up and forget what that asked for.
    async fn signed_up(&self) -> String {
        let secret = self.sign_up().await.unwrap().session_secret;
        self.requests();
        secret
    }

    /// What the homeserver was asked since the last call of this.
    pub(super) fn requests(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().unwrap().requests)
    }

    pub(super) fn refuse(&self, line: &'static str) {
        self.state.lock().unwrap().refuse.push(line);
    }

    /// Store a file as another holder of the identity's keys would.
    fn written_elsewhere(&self, path: &str, content: &[u8]) {
        let mut state = self.state.lock().unwrap();
        state.files.insert(path.into(), content.to_vec());
    }

    async fn sign_in(&self) -> String {
        let session = pubky_grant_sign_in(
            hex::encode(self.user.secret()),
            CLIENT_ID.into(),
            pubky_app_profile_session_capabilities(),
        )
        .await
        .unwrap();
        self.requests();
        session.session_secret
    }

    fn file(&self, path: &str) -> Option<Vec<u8>> {
        self.state.lock().unwrap().files.get(path).cloned()
    }
}

/// `requests` of a short way with its two looks in a fixed order.
fn sorted_reads(mut requests: Vec<String>) -> Vec<String> {
    if let Some(looks) = requests.get_mut(1..3) {
        looks.sort();
    }
    requests
}

async fn save(
    secret: &str,
    name: &str,
    expected_revision: Option<String>,
) -> Result<PubkyProfileSnapshot, PubkyError> {
    let update = PubkyProfileUpdate {
        name: Some(name.into()),
        bio: None,
        image: None,
        links: None,
    };
    publish_pubky_profile(secret.into(), update, expected_revision).await
}

#[tokio::test]
async fn the_first_save_after_a_sign_up_locks_looks_writes_and_unlocks() {
    let _client = CLIENT_CONFIG.lock().await;
    let world = World::start().await;
    let secret = world.signed_up().await;

    let saved = save(&secret, "Alice", None).await.unwrap();

    assert_eq!(sorted_reads(world.requests()), SHORT_WAY);
    assert_eq!(saved.profile.name, "Alice");
    assert_eq!(saved.public_key, world.user.public_key().z32());
    let stored = String::from_utf8(world.file(PROFILE).unwrap()).unwrap();
    assert!(stored.contains("Alice"), "{stored}");
    default_client().await;
}

#[tokio::test]
async fn a_second_save_goes_the_full_way() {
    let _client = CLIENT_CONFIG.lock().await;
    let world = World::start().await;
    let secret = world.signed_up().await;
    save(&secret, "Alice", None).await.unwrap();
    world.requests();

    let result = save(&secret, "Bob", None).await;

    assert!(
        matches!(result, Err(PubkyError::ConcurrentUpdate { .. })),
        "{result:?}"
    );
    assert_eq!(world.requests()[0], FLAG_READ);
    default_client().await;
}

#[tokio::test]
async fn an_account_that_was_there_already_goes_the_full_way() {
    let _client = CLIENT_CONFIG.lock().await;
    let world = World::start().await;
    world.state.lock().unwrap().has_account = true;
    let secret = world.signed_up().await;

    save(&secret, "Alice", None).await.unwrap();

    assert_eq!(world.requests(), FULL_WAY);
    default_client().await;
}

#[tokio::test]
async fn an_interrupted_sign_up_goes_the_full_way() {
    let _client = CLIENT_CONFIG.lock().await;
    // The account is created and the session fails: the app either signs up
    // again, or signs in.
    for signs_up_again in [true, false] {
        let world = World::start().await;
        world.refuse(SESSION);
        world.sign_up().await.unwrap_err();
        assert!(world.requests().iter().any(|line| line == SIGN_UP));

        let secret = if signs_up_again {
            world.signed_up().await
        } else {
            world.sign_in().await
        };
        save(&secret, "Alice", None).await.unwrap();

        assert_eq!(world.requests(), FULL_WAY, "{signs_up_again}");
    }
    default_client().await;
}

#[tokio::test]
async fn a_profile_written_meanwhile_is_reported_as_changed() {
    let _client = CLIENT_CONFIG.lock().await;
    for path in [PROFILE, OLD_LAYOUT_PROFILE] {
        let world = World::start().await;
        let secret = world.signed_up().await;
        let theirs = br#"{"name":"Theirs"}"#.to_vec();
        world.written_elsewhere(path, &theirs);

        let result = save(&secret, "Alice", None).await;

        assert!(
            matches!(result, Err(PubkyError::ConcurrentUpdate { .. })),
            "{path}: {result:?}"
        );
        let requests = world.requests();
        assert!(
            !requests.iter().any(|line| line.starts_with("PUT")),
            "{path}"
        );
        assert!(requests.iter().any(|line| line == UNLOCK), "{path}");
        assert_eq!(world.file(path), Some(theirs), "{path}");
    }
    default_client().await;
}

#[tokio::test]
async fn pubky_app_data_written_after_the_sign_up_leads_to_the_full_way() {
    let _client = CLIENT_CONFIG.lock().await;
    // Also after a sign-out: the listing decides, not what is remembered.
    for signs_out in [false, true] {
        let world = World::start().await;
        let mut secret = world.signed_up().await;
        if signs_out {
            pubky_revoke_grant_session(secret, CLIENT_ID.into())
                .await
                .unwrap();
            secret = world.sign_in().await;
        }
        world.written_elsewhere(FOLLOW, b"{}");

        save(&secret, "Alice", None).await.unwrap();

        let requests = world.requests();
        assert_eq!(requests[0], LOCK, "{signs_out}: {requests:?}");
        let released = requests.iter().position(|line| line == UNLOCK).unwrap();
        let both_locked = requests.iter().position(|line| line == OLD_LAYOUT_LOCK);
        assert!(Some(released) < both_locked, "{signs_out}: {requests:?}");
        assert!(world.file(OLD_LAYOUT_PROFILE).is_some(), "{signs_out}");
        assert_eq!(world.file(PROFILE), None, "{signs_out}");
    }
    default_client().await;
}

#[tokio::test]
async fn a_found_profile_is_reported_with_pubky_app_data_there_too() {
    let _client = CLIENT_CONFIG.lock().await;
    let world = World::start().await;
    let secret = world.signed_up().await;
    world.written_elsewhere(PROFILE, br#"{"name":"Theirs"}"#);
    world.written_elsewhere(FOLLOW, b"{}");

    let result = save(&secret, "Alice", None).await;

    assert!(
        matches!(result, Err(PubkyError::ConcurrentUpdate { .. })),
        "{result:?}"
    );
    // No full way, which a delete of that profile could let through.
    assert_eq!(
        sorted_reads(world.requests()),
        [LOCK, OLD_LAYOUT_LIST, READ, UNLOCK]
    );
    default_client().await;
}

#[tokio::test]
async fn a_failed_release_is_sent_again_before_the_full_way() {
    let _client = CLIENT_CONFIG.lock().await;
    // The release is lost on the way there, or its answer on the way back.
    for answer_lost in [false, true] {
        let world = World::start().await;
        let secret = world.signed_up().await;
        world.written_elsewhere(FOLLOW, b"{}");
        if answer_lost {
            world.state.lock().unwrap().loses_release_answer = true;
        } else {
            world.refuse(UNLOCK);
        }

        save(&secret, "Alice", None).await.unwrap();

        let requests = sorted_reads(world.requests());
        assert_eq!(
            requests[..5],
            [LOCK, OLD_LAYOUT_LIST, READ, UNLOCK, UNLOCK],
            "{answer_lost}"
        );
        assert!(world.file(OLD_LAYOUT_PROFILE).is_some(), "{answer_lost}");
    }
    default_client().await;
}

#[tokio::test]
async fn a_lock_that_cannot_be_released_ends_the_save() {
    let _client = CLIENT_CONFIG.lock().await;
    let world = World::start().await;
    let secret = world.signed_up().await;
    world.written_elsewhere(FOLLOW, b"{}");
    world.refuse(UNLOCK);
    world.refuse(UNLOCK);

    let result = save(&secret, "Alice", None).await;

    assert!(
        matches!(result, Err(PubkyError::Transport { .. })),
        "{result:?}"
    );
    assert_eq!(
        sorted_reads(world.requests()),
        [LOCK, OLD_LAYOUT_LIST, READ, UNLOCK, UNLOCK]
    );
    assert_eq!(world.file(OLD_LAYOUT_PROFILE), None);
    default_client().await;
}

#[tokio::test]
async fn a_failed_look_writes_nothing() {
    let _client = CLIENT_CONFIG.lock().await;
    for refused in [READ, OLD_LAYOUT_LIST] {
        let world = World::start().await;
        let secret = world.signed_up().await;
        world.refuse(refused);

        save(&secret, "Alice", None).await.unwrap_err();

        let requests = world.requests();
        assert!(!requests.iter().any(|line| line == WRITE), "{refused}");
        assert!(requests.iter().any(|line| line == UNLOCK), "{refused}");
        assert_eq!(world.file(PROFILE), None, "{refused}");
    }
    default_client().await;
}

#[tokio::test]
async fn only_the_first_save_after_a_sign_up_takes_the_short_way() {
    let _client = CLIENT_CONFIG.lock().await;
    // A first save whose write fails, and one that names a revision.
    for revision in [None, Some("revision".to_string())] {
        let world = World::start().await;
        let secret = world.signed_up().await;
        if revision.is_none() {
            world.refuse(WRITE);
        }
        save(&secret, "Alice", revision).await.unwrap_err();
        world.requests();

        save(&secret, "Alice", None).await.unwrap();

        assert_eq!(world.requests(), FULL_WAY);
    }
    default_client().await;
}

#[tokio::test]
async fn another_write_under_a_profile_folder_ends_the_short_way() {
    let _client = CLIENT_CONFIG.lock().await;
    for (path, deletes, full_way) in [
        ("/pub/pubky.app/follows/someone", false, true),
        ("pub/social/v1/files/avatar", false, true),
        ("/pub/pubky.app/follows/someone", true, true),
        ("/pub/paykit.app/endpoint", false, false),
    ] {
        let world = World::start().await;
        let secret = world.signed_up().await;
        // The stand-in takes the write whatever the session's paths are.
        if deletes {
            pubky_session_delete(secret.clone(), path.into())
                .await
                .unwrap();
        } else {
            pubky_session_put(secret.clone(), path.into(), b"{}".to_vec())
                .await
                .unwrap();
        }
        world.requests();

        save(&secret, "Alice", None).await.unwrap();

        let requests = world.requests();
        let start = if full_way { FLAG_READ } else { LOCK };
        assert_eq!(requests[0], start, "{path} {deletes}: {requests:?}");
    }
    default_client().await;
}

#[tokio::test]
async fn a_client_change_ends_the_short_way() {
    let _client = CLIENT_CONFIG.lock().await;
    let world = World::start().await;
    let secret = world.signed_up().await;

    world.change_client();
    save(&secret, "Alice", None).await.unwrap();

    // The new client restores the session first.
    assert_eq!(world.requests()[..2], [SESSION, FLAG_READ]);
    default_client().await;
}
