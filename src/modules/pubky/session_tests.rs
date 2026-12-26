//! Tests for listing a directory through a session and for the check of a
//! session's homeserver, through the exported calls, against local stand-ins
//! for the homeserver and the PKARR relay.

use std::sync::Arc;
use std::time::{Duration, Instant};

use pubky::pkarr::dns::rdata::SVCB;
use pubky::pkarr::{Cache, InMemoryCache, SignedPacket, Timestamp};
use pubky::{Keypair, PublicKey};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

use super::client::use_test_client;
use super::identity_tests::{grant_secret, CLIENT_CONFIG};
use super::read_limit_tests::{
    assert_closed_at_limit, assert_over_limit, default_client, request_head, Answer, Folder,
    Homeserver, FOLDER, GRANT_SESSION, LIMIT_MS, SESSION,
};
use super::session::list_files;
use super::PubkyError;
use crate::{pubky_session_is_current, pubky_session_list_files};

async fn list(secret: String, timeout_ms: Option<u64>) -> Result<Vec<String>, PubkyError> {
    pubky_session_list_files(secret, "/priv/folder/".into(), timeout_ms).await
}

/// A homeserver whose folder holds this many files, and which gives at most 100
/// of them in a page.
async fn holding(files: usize) -> Homeserver {
    let homeserver = Homeserver::start(&[]).await;
    homeserver.script.lock().unwrap().folder = Folder {
        entries: names(files),
        page: Some(100),
        ..Folder::default()
    };
    homeserver
}

fn names(files: usize) -> Vec<String> {
    (0..files).map(|file| format!("{file:04}")).collect()
}

#[tokio::test]
async fn a_list_has_the_files_of_every_page() {
    let _client = CLIENT_CONFIG.lock().await;
    // Files, the homeserver's own page size, and requests: the last one finds
    // an empty page. A missing folder needs only one.
    for (files, page, requests) in [
        (0, None, 1),
        (1, None, 2),
        (999, None, 2),
        (1_000, None, 2),
        (1_001, None, 3),
        (2_500, None, 4),
        (250, Some(100), 4),
        (101, Some(1), 102),
    ] {
        let homeserver = holding(files).await;
        homeserver.script.lock().unwrap().folder.page = page;
        let listed = list(homeserver.secret(), None).await.unwrap();
        assert_eq!(listed, names(files), "{files} files, {page:?}");
        assert_eq!(homeserver.count(FOLDER), requests, "{files} files");
    }
    default_client().await;
}

#[tokio::test]
async fn a_list_stays_at_the_homeserver_where_it_began() {
    let _client = CLIENT_CONFIG.lock().await;
    let (first, second) = (["a", "c"], ["b", "d"]);
    for (here, elsewhere) in [(first, second), (second, first)] {
        for is_grant in [false, true] {
            let homeserver = Homeserver::start(&[]).await;
            let other = homeserver.start_another().await;
            for (homeserver, files) in [(&homeserver, here), (&other, elsewhere)] {
                homeserver.script.lock().unwrap().folder = Folder {
                    entries: files.map(String::from).to_vec(),
                    page: Some(1),
                    ..Folder::default()
                };
            }
            let secret = if is_grant {
                homeserver.grant()
            } else {
                homeserver.secret()
            };
            // The identity moves while the first of three pages is served.
            homeserver.script.lock().unwrap().meanwhile = Some(Box::new(other.name_it()));
            let listed = list(secret.clone(), None).await.unwrap();
            assert_eq!(listed, here, "grant: {is_grant}");
            assert_eq!((homeserver.count(FOLDER), other.count(FOLDER)), (3, 0));

            // A grant names its homeserver, a cookie doesn't.
            let next = if is_grant { here } else { elsewhere };
            let listed = list(secret, None).await.unwrap();
            assert_eq!(listed, next, "grant: {is_grant}");
        }
    }
    default_client().await;
}

#[tokio::test]
async fn a_list_has_plain_names_and_no_folders() {
    let _client = CLIENT_CONFIG.lock().await;
    let homeserver = Homeserver::start(&[]).await;
    let entries = ["a b", "a%20b", "folder", "folder/", "ü"];
    homeserver.script.lock().unwrap().folder = Folder {
        entries: entries.map(String::from).to_vec(),
        // Each one is a cursor too.
        page: Some(1),
        ..Folder::default()
    };
    let listed = list(homeserver.secret(), None).await.unwrap();
    assert_eq!(listed, ["a b", "a%20b", "folder", "ü"]);
    default_client().await;
}

#[tokio::test]
async fn only_a_missing_folder_is_an_empty_list() {
    let _client = CLIENT_CONFIG.lock().await;
    for status in [404, 410] {
        let homeserver = holding(3).await;
        homeserver.script.lock().unwrap().next = vec![(FOLDER, Answer::Status(status))];
        let listed = list(homeserver.secret(), None).await.unwrap();
        assert!(listed.is_empty(), "{status}: {listed:?}");
    }
    for later_page in [false, true] {
        for status in [401, 403, 404, 410, 429, 500] {
            if !later_page && matches!(status, 404 | 410) {
                continue;
            }
            let homeserver = holding(101).await;
            let mut next = vec![(FOLDER, Answer::Status(status))];
            if later_page {
                next.insert(0, (FOLDER, Answer::Usual));
            }
            homeserver.script.lock().unwrap().next = next;
            let error = list(homeserver.secret(), None).await.unwrap_err();
            let as_expected = match &error {
                PubkyError::Identity { .. } => matches!(status, 401 | 403),
                PubkyError::Transport { .. } => matches!(status, 429 | 500),
                PubkyError::FetchFailed { .. } => matches!(status, 404 | 410),
                _ => false,
            };
            // Both apps match on the reason of a refusal.
            let context = match status {
                401 | 403 => "Pubky session rejected",
                _ => "list Pubky directory",
            };
            let reason = format!("{context} (HTTP {status})");
            assert!(
                as_expected && error.to_string().ends_with(&format!(": {reason}")),
                "{status}: {error:?}"
            );
        }
    }
    // Refused before the folder was asked for.
    for status in [401, 403] {
        let homeserver = holding(3).await;
        for (secret, restore) in [
            (homeserver.secret(), SESSION),
            (homeserver.grant(), GRANT_SESSION),
        ] {
            homeserver.script.lock().unwrap().next = vec![(restore, Answer::Status(status))];
            let result = list(secret, None).await;
            assert!(
                matches!(result, Err(PubkyError::AuthFailed { .. })),
                "{restore}, {status}: {result:?}"
            );
        }
        assert_eq!(homeserver.count(FOLDER), 0);
    }
    default_client().await;
}

#[tokio::test]
async fn a_list_starts_over_with_a_restored_session() {
    let _client = CLIENT_CONFIG.lock().await;
    let homeserver = holding(150).await;
    list(homeserver.secret(), None).await.unwrap();
    // The homeserver drops the session after the first page.
    homeserver.script.lock().unwrap().next = vec![
        (FOLDER, Answer::Usual),
        (FOLDER, Answer::Status(401)),
        (SESSION, Answer::Status(401)),
    ];
    let listed = list(homeserver.secret(), None).await.unwrap();
    assert_eq!(listed, names(150));
    // Three for each whole list, and the two before the session was restored.
    assert_eq!(homeserver.count(FOLDER), 3 + 2 + 3);
    default_client().await;
}

#[tokio::test]
async fn a_failed_grant_renewal_is_no_missing_folder() {
    let _client = CLIENT_CONFIG.lock().await;
    for status in [404, 410] {
        let homeserver = holding(150).await;
        let grant = homeserver.grant();
        assert_eq!(list(grant.clone(), None).await.unwrap(), names(150));

        for renewals_before in [0, 1] {
            let mut attempt = vec![(GRANT_SESSION, Answer::Usual); renewals_before];
            attempt.push((GRANT_SESSION, Answer::Status(status)));
            // Refused once, the session is restored and the list starts over.
            homeserver.script.lock().unwrap().next = attempt.clone();
            let listed = list(grant.clone(), None).await.unwrap();
            assert_eq!(listed, names(150), "{status} after {renewals_before}");

            let restore = [(GRANT_SESSION, Answer::Usual)];
            homeserver.script.lock().unwrap().next = [&attempt[..], &restore, &attempt].concat();
            let result = list(grant.clone(), None).await;
            assert!(
                matches!(&result, Err(PubkyError::Identity { reason })
                    if *reason == format!("renew Pubky grant session (HTTP {status})")),
                "{status} after {renewals_before}: {result:?}"
            );
            assert!(homeserver.script.lock().unwrap().next.is_empty());
        }

        // Restored, then renewed before each of its three pages and never with
        // the listing request, whose 404 has to be the folder's.
        let before = homeserver.count(GRANT_SESSION);
        assert_eq!(list(grant, None).await.unwrap(), names(150));
        assert_eq!(homeserver.count(GRANT_SESSION) - before, 3);
    }
    default_client().await;
}

#[tokio::test]
async fn a_list_that_does_not_end_fails() {
    let _client = CLIENT_CONFIG.lock().await;
    let homeserver = holding(3).await;
    homeserver.script.lock().unwrap().folder.ignores_cursor = true;
    let result = list(homeserver.secret(), None).await;
    assert!(
        matches!(&result, Err(PubkyError::InvalidInput { reason })
            if reason.contains("cursor did not advance")),
        "{result:?}"
    );
    assert_eq!(homeserver.count(FOLDER), 2);

    let homeserver = holding(3).await;
    homeserver.script.lock().unwrap().folder.page = Some(1);
    let secret = homeserver.secret();
    let list_up_to = |pages, bytes| list_files(&secret, "/priv/folder/", pages, bytes);
    // Three names of four bytes each.
    assert_eq!(list_up_to(3, 12).await.unwrap(), names(3));
    for (pages, bytes, exceeded) in [(2, 12, "exceeded 2 pages"), (3, 11, "exceeded 11 bytes")] {
        let result = list_up_to(pages, bytes).await;
        assert!(
            matches!(&result, Err(PubkyError::InvalidInput { reason })
                if reason.ends_with(exceeded)),
            "{result:?}"
        );
    }
    default_client().await;
}

#[tokio::test]
async fn a_list_refuses_a_page_over_its_size_limit() {
    let _client = CLIENT_CONFIG.lock().await;
    let homeserver = Homeserver::start(&[]).await;
    let long = "a".repeat(5_000);
    let entries = names(1_000).into_iter().map(|name| name + &long).collect();
    homeserver.script.lock().unwrap().folder.entries = entries;
    for answer in [Answer::Usual, Answer::NoLength] {
        homeserver.script.lock().unwrap().next = vec![(FOLDER, answer)];
        let result = list(homeserver.secret(), None).await;
        assert!(
            matches!(&result, Err(PubkyError::InvalidInput { reason })
                if reason == "list Pubky directory: response exceeds 4096000 bytes"),
            "{answer:?}: {:?}",
            result.map(|names| names.len())
        );
    }
    default_client().await;
}

#[tokio::test]
async fn the_limit_covers_every_page_of_a_list() {
    let _client = CLIENT_CONFIG.lock().await;
    for pages_before in [0, 1] {
        for answer in [Answer::Silence, Answer::HalfABody] {
            let mut homeserver = holding(150).await;
            let mut next = vec![(FOLDER, Answer::Usual); pages_before];
            next.push((FOLDER, answer));
            homeserver.script.lock().unwrap().next = next;
            let case = format!("list, {answer:?} after {pages_before} pages");
            let called = Instant::now();
            assert_over_limit(list(homeserver.secret(), LIMIT_MS).await);
            assert_closed_at_limit(&mut homeserver.closed, called, FOLDER, &case).await;
            assert_eq!(homeserver.count(FOLDER), pages_before + 1);

            assert_eq!(
                list(homeserver.secret(), Some(3_000)).await.unwrap(),
                names(150)
            );
        }
    }
    default_client().await;
}

#[tokio::test]
async fn a_list_refuses_a_path_that_is_no_folder_and_a_zero_limit() {
    for (path, timeout_ms) in [
        ("/priv/folder", None),
        ("/priv/my folder/", None),
        ("/priv/../folder/", None),
        ("/priv/folder/", Some(0)),
    ] {
        let result = pubky_session_list_files("secret".into(), path.into(), timeout_ms).await;
        assert!(
            matches!(result, Err(PubkyError::InvalidInput { .. })),
            "{path}, {timeout_ms:?}: {result:?}"
        );
    }
}

const NOW: Duration = Duration::from_secs(1);
const BEFORE: Duration = Duration::from_secs(60);

/// A user's identity record of this age that names `target`, or nothing.
fn record(user: &Keypair, target: Option<&str>, age: Duration) -> SignedPacket {
    let signed_at = Timestamp::now().as_u64() - age.as_micros() as u64;
    let mut builder = SignedPacket::builder().timestamp(Timestamp::from(signed_at));
    if let Some(target) = target {
        let target = SVCB::new(0, target.try_into().unwrap());
        builder = builder.https("_pubky".try_into().unwrap(), target, 3600);
    }
    builder.sign(user).unwrap()
}

/// Point the shared client at the PKARR relay at `address` and at a cache that
/// holds `cached`, and return that cache. Hold [`CLIENT_CONFIG`].
fn use_relay(address: &str, cached: Option<&SignedPacket>) -> Arc<InMemoryCache> {
    let cache = Arc::new(InMemoryCache::new(10.try_into().unwrap()));
    if let Some(cached) = cached {
        cache.put(&cached.public_key().into(), cached);
    }
    let mut client = pubky::PubkyHttpClient::builder();
    client.pkarr(|pkarr| {
        pkarr
            .no_default_network()
            .relays(&[address])
            .unwrap()
            .cache(cache.clone())
    });
    use_test_client(pubky::Pubky::with_client(client.build().unwrap()));
    cache
}

async fn answer(mut stream: TcpStream, status: u16, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(&[head.as_bytes(), body].concat()).await;
}

/// [`use_relay`] with one that gives this answer to every request, or none.
async fn relay(answers: Option<(u16, Vec<u8>)>, cached: Option<&SignedPacket>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    use_relay(
        &format!("http://{}", listener.local_addr().unwrap()),
        cached,
    );
    tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = request_head(&mut stream).await;
            match &answers {
                Some((status, body)) => answer(stream, *status, body).await,
                None => open.push(stream),
            }
        }
    });
}

/// A grant session at `homeserver`.
struct Session {
    user: Keypair,
    homeserver: PublicKey,
    secret: String,
}

impl Session {
    fn new() -> Self {
        let user = Keypair::random();
        let homeserver = Keypair::random().public_key();
        let secret = grant_secret(&user, &homeserver, u64::MAX);
        Self {
            user,
            homeserver,
            secret,
        }
    }

    /// The user's record of this age that names the session's homeserver.
    fn here(&self, age: Duration) -> SignedPacket {
        record(&self.user, Some(&self.homeserver.z32()), age)
    }

    /// The same for another homeserver.
    fn moved(&self, age: Duration) -> SignedPacket {
        let other = Keypair::random().public_key();
        record(&self.user, Some(&other.z32()), age)
    }

    async fn is_current(&self) -> Result<bool, PubkyError> {
        pubky_session_is_current(self.secret.clone(), None).await
    }
}

#[tokio::test]
async fn a_session_is_current_while_the_record_names_its_homeserver() {
    let _client = CLIENT_CONFIG.lock().await;
    let session = Session::new();
    let (here, moved) = (|age| session.here(age), |age| session.moved(age));
    let naming = |target| record(&session.user, target, NOW);
    for (case, fetched, cached, current) in [
        ("nothing cached", here(NOW), None, true),
        ("moved, nothing cached", moved(NOW), None, false),
        ("nothing changed", here(BEFORE), Some(here(BEFORE)), true),
        // The cached record alone would still say yes.
        ("moved since", moved(NOW), Some(here(BEFORE)), false),
        ("moved back since", here(NOW), Some(moved(BEFORE)), true),
        // The relay has not seen a move that this client has.
        ("relay behind", here(BEFORE), Some(moved(NOW)), false),
        // Not known to the network yet, so not `true` yet.
        (
            "moved back, relay behind",
            moved(BEFORE),
            Some(here(NOW)),
            false,
        ),
        ("renewed, relay behind", here(BEFORE), Some(here(NOW)), true),
        ("no homeserver", naming(None), Some(here(BEFORE)), false),
        (
            "no homeserver key",
            naming(Some("example.com")),
            Some(here(BEFORE)),
            false,
        ),
    ] {
        let answer = (200, fetched.to_relay_payload().to_vec());
        relay(Some(answer), cached.as_ref()).await;
        assert_eq!(session.is_current().await.unwrap(), current, "{case}");
    }
    default_client().await;
}

#[tokio::test]
async fn a_move_seen_during_the_check_counts() {
    let _client = CLIENT_CONFIG.lock().await;
    let session = Session::new();
    let (here, moved) = (session.here(BEFORE), session.moved(NOW));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let cache = use_relay(&address, Some(&here));
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = request_head(&mut stream).await;
            // Another call learns of the move before this relay answers.
            cache.put(&moved.public_key().into(), &moved);
            answer(stream, 200, &here.to_relay_payload()).await;
        }
    });
    assert!(!session.is_current().await.unwrap());
    default_client().await;
}

#[tokio::test]
async fn a_record_that_cannot_be_read_does_not_tell_whether_a_session_is_current() {
    let _client = CLIENT_CONFIG.lock().await;
    let session = Session::new();
    let forged = record(&Keypair::random(), Some(&session.homeserver.z32()), NOW);
    // The cached record names the session's homeserver, which decides nothing.
    let cached = session.here(BEFORE);
    for (case, answer) in [
        ("not found", (404, vec![])),
        ("relay failure", (500, vec![])),
        ("forged", (200, forged.to_relay_payload().to_vec())),
        ("no record", (200, b"no record".to_vec())),
    ] {
        relay(Some(answer), Some(&cached)).await;
        let result = session.is_current().await;
        assert!(
            matches!(result, Err(PubkyError::Transport { .. })),
            "{case}: {result:?}"
        );
    }

    // Nothing listens here once the listener is gone.
    let gone = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", gone.local_addr().unwrap());
    drop(gone);
    use_relay(&address, Some(&cached));
    let result = session.is_current().await;
    assert!(
        matches!(result, Err(PubkyError::Transport { .. })),
        "{result:?}"
    );

    relay(None, Some(&cached)).await;
    assert_over_limit(pubky_session_is_current(session.secret.clone(), LIMIT_MS).await);
    default_client().await;
}

#[tokio::test]
async fn only_a_grant_session_can_be_current() {
    let user = Keypair::random().public_key().z32();
    for secret in [format!("{user}:cookie"), "secret".into()] {
        let result = pubky_session_is_current(secret, None).await;
        assert!(
            matches!(result, Err(PubkyError::Identity { .. })),
            "{result:?}"
        );
    }
}
