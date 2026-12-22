//! Tests for the calls that connect and disconnect a shop, against local
//! stand-ins for the relay and the homeserver.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crypto_secretbox::aead::{Aead, KeyInit};
use crypto_secretbox::XSalsa20Poly1305;
use proptest::prelude::*;
use pubky::{Capabilities, Capability, CookieSessionRecord, PubkySigner, PublicKey};
use pubky_common::auth::grant_session_responses::GrantInfo;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

use super::companion_claim::{
    derive_channel_id, parse_companion_request, MAX_COMPANION_MESSAGE_LEN,
};
use super::revoke_grants::{names_path, revoke_grants_for_path};
use super::*;

const PARAMETER: &str = "x-bitkit-claim";
const CLAIM_TYPE: &str = "watch-only-account-v1.usdt-address-v1";
const CAPS: &str = "/pub/pubky-dispatch/v1/apps/example.json:rw";
const SECRET: [u8; 32] = [7; 32];

/// One HTTP request: its head and its body.
async fn read_request(stream: &mut (impl AsyncRead + Unpin)) -> (String, Vec<u8>) {
    let mut request = Vec::new();
    let end = loop {
        assert_ne!(stream.read_buf(&mut request).await.unwrap(), 0);
        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
    };
    let head = String::from_utf8(request[..end].to_vec()).unwrap();
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(": ")?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.parse().unwrap())
        })
        .unwrap_or(0);
    let mut body = request.split_off(end + 4);
    while body.len() < length {
        assert_ne!(stream.read_buf(&mut body).await.unwrap(), 0);
    }
    (head, body)
}

/// A local relay that answers every post with `status`, and the path and body
/// of each post it got.
async fn relay(status: &'static str) -> (String, UnboundedReceiver<(String, Vec<u8>)>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/inbox", listener.local_addr().unwrap());
    let (sender, posts) = unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (head, body) = read_request(&mut stream).await;
            let path = head.split(' ').nth(1).unwrap().to_string();
            sender.send((path, body)).unwrap();
            let reply =
                format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    (url, posts)
}

/// A shop's sign-in link: a grant request with a Dispatch request and a Bitkit claim.
fn shop_url(relay: &str) -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let mut url = url::Url::parse("pubkyauth://signin_grant").unwrap();
    url.query_pairs_mut()
        .append_pair("caps", CAPS)
        .append_pair("relay", relay)
        .append_pair("secret", &URL_SAFE_NO_PAD.encode(SECRET))
        .append_pair("cid", "shop.example")
        .append_pair("cpk", &pubky::Keypair::random().public_key().z32())
        .append_pair("x-pubky-dispatch-claim", "app-approval-v1")
        .append_pair("x-pubky-dispatch-request", "eyJ2IjoxfQ")
        .append_pair("x-pubky-dispatch-origin", "https://dispatch.example")
        .append_pair(PARAMETER, CLAIM_TYPE);
    url.to_string()
}

async fn deliver(url: &str, message: Vec<u8>) -> Result<(), PubkyCompanionClaimError> {
    pubky_deliver_companion_message(url.into(), PARAMETER.into(), CLAIM_TYPE.into(), message).await
}

#[tokio::test]
async fn a_companion_message_arrives_as_given_on_the_claim_channel() {
    let (relay, mut posts) = relay("200 OK").await;
    let url = shop_url(&relay);
    for message in [vec![2], vec![9; MAX_COMPANION_MESSAGE_LEN]] {
        deliver(&url, message.clone()).await.unwrap();

        let (path, body) = posts.try_recv().unwrap();
        assert_eq!(
            path,
            format!("/inbox/{}", derive_channel_id(CLAIM_TYPE, &SECRET))
        );
        assert!(body.len() <= 2048, "the relay refuses {} bytes", body.len());
        let (nonce, ciphertext) = body.split_at(24);
        let opened = XSalsa20Poly1305::new(&SECRET.into())
            .decrypt(nonce.into(), ciphertext)
            .unwrap();
        assert_eq!(opened, message);
        // One delivery, and no approval.
        assert!(posts.try_recv().is_err());
    }
}

#[tokio::test]
async fn a_companion_message_the_relay_cannot_take_is_not_sent() {
    let (relay, mut posts) = relay("200 OK").await;
    let url = shop_url(&relay);
    for message in [vec![], vec![9; MAX_COMPANION_MESSAGE_LEN + 1]] {
        assert!(matches!(
            deliver(&url, message).await,
            Err(PubkyCompanionClaimError::InvalidClaim { .. })
        ));
    }
    assert!(posts.try_recv().is_err());
}

#[tokio::test]
async fn a_companion_message_needs_a_link_that_announces_it() {
    let (relay, mut posts) = relay("200 OK").await;
    let url = shop_url(&relay);
    let secret = "&secret=BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc";
    assert!(url.contains(secret));
    for bad in [
        url.replace("pubkyauth://", "https://"),
        url.replace("signin_grant", "signin"),
        url.replace(PARAMETER, "x-other-claim"),
        url.replace(CLAIM_TYPE, "watch-only-account-v1"),
        format!("{url}&{PARAMETER}={CLAIM_TYPE}"),
        format!("{url}{secret}"),
        url.replace(secret, ""),
        shop_url("ftp://127.0.0.1/inbox"),
    ] {
        let result = deliver(&bad, vec![2]).await;
        assert!(
            matches!(result, Err(PubkyCompanionClaimError::InvalidAuthUrl { .. })),
            "{bad}: {result:?}"
        );
    }
    let result =
        pubky_deliver_companion_message(url, "x claim".into(), CLAIM_TYPE.into(), vec![2]).await;
    assert!(matches!(
        result,
        Err(PubkyCompanionClaimError::InvalidClaim { .. })
    ));
    assert!(posts.try_recv().is_err());
}

#[tokio::test]
async fn a_companion_message_the_relay_refuses_is_a_delivery_failure() {
    let (relay, _posts) = relay("503 Service Unavailable").await;
    assert!(matches!(
        deliver(&shop_url(&relay), vec![2]).await,
        Err(PubkyCompanionClaimError::RelayDeliveryFailure { reason }) if reason.contains("503")
    ));
}

#[tokio::test]
async fn a_grant_approval_accepts_a_link_with_dispatch_parameters() {
    let (relay, mut posts) = relay("200 OK").await;
    pubky_approve_grant_auth(
        shop_url(&relay),
        CAPS.into(),
        "shop.example".into(),
        hex::encode(pubky::Keypair::random().secret()),
    )
    .await
    .unwrap();

    let (path, body) = posts.try_recv().unwrap();
    assert_ne!(
        path,
        format!("/inbox/{}", derive_channel_id(CLAIM_TYPE, &SECRET))
    );
    let grant = pubky_common::crypto::decrypt(&body, &SECRET).unwrap();
    let claims = pubky::GrantClaims::decode(std::str::from_utf8(&grant).unwrap()).unwrap();
    assert_eq!(claims.client_id.as_str(), "shop.example");
    assert_eq!(pubky::Capabilities::from(claims.caps).to_string(), CAPS);
}

const APP: &str = "/pub/pubky-dispatch/v1/apps/app.json";

/// A homeserver account that lists grants and ends them.
#[derive(Default)]
struct Account {
    grants: Vec<GrantInfo>,
    /// Status of the answer to ending the grant of this client.
    refusals: HashMap<&'static str, u16>,
    /// How many of the next sign-outs are answered with 503.
    failing_sign_outs: usize,
    signed_in: bool,
    requests: Vec<String>,
}

impl Account {
    fn answer(&mut self, user: &PublicKey, head: &str) -> (u16, Vec<u8>) {
        let request = head.lines().next().unwrap().trim_end_matches(" HTTP/1.1");
        self.requests.push(request.to_string());
        if request == "POST /session" {
            self.signed_in = true;
            let root = Capabilities::from(vec![Capability::root()]);
            return (200, CookieSessionRecord::new(user, root, None).serialize());
        }
        if !self.signed_in || !head.contains(&format!("{}=session", user.z32())) {
            return (401, vec![]);
        }
        match request.split_once(' ').unwrap() {
            ("DELETE", "/session") if self.failing_sign_outs > 0 => {
                self.failing_sign_outs -= 1;
                return (503, vec![]);
            }
            ("DELETE", "/session") => self.signed_in = false,
            ("GET", "/auth/grant/sessions") => {
                return (200, serde_json::to_vec(&self.grants).unwrap());
            }
            ("DELETE", path) => {
                let id = path.strip_prefix("/auth/grant/session/").unwrap();
                let at = self.grants.iter().position(|g| g.grant_id.as_str() == id);
                let at = at.expect("only a listed grant is ended");
                if let Some(status) = self.refusals.get(self.grants[at].client_id.as_str()) {
                    return (*status, vec![]);
                }
                self.grants.remove(at);
            }
            _ => return (404, vec![]),
        }
        (200, vec![])
    }

    fn clients(&self) -> Vec<&str> {
        self.grants.iter().map(|g| g.client_id.as_str()).collect()
    }
}

/// An identity on a local homeserver that holds `grants` (client ID and
/// capabilities), found through a PKARR cache and no network.
async fn account(grants: &[(&str, &str)]) -> (PubkySigner, Arc<Mutex<Account>>) {
    use pubky::pkarr::{self, dns::rdata::SVCB, Cache, InMemoryCache, SignedPacket};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let homeserver = pkarr::Keypair::random();
    let identity = pubky::Keypair::random();
    let mut endpoint = SVCB::new(1, ".".try_into().unwrap());
    endpoint.set_port(address.port());
    let homeserver_record = SignedPacket::builder()
        .https(".".try_into().unwrap(), endpoint, 3600)
        .address(".".try_into().unwrap(), address.ip(), 3600)
        .sign(&homeserver)
        .unwrap();
    let host = homeserver.public_key().to_string();
    let identity_record = SignedPacket::builder()
        .https(
            "_pubky".try_into().unwrap(),
            SVCB::new(0, host.as_str().try_into().unwrap()),
            3600,
        )
        .sign(&pkarr::Keypair::from_secret_key(&identity.secret()))
        .unwrap();
    let cache = Arc::new(InMemoryCache::new(10.try_into().unwrap()));
    for record in [&homeserver_record, &identity_record] {
        cache.put(&record.public_key().into(), record);
    }
    let mut client = pubky::PubkyHttpClient::builder();
    client.pkarr(|pkarr| {
        pkarr
            .no_default_network()
            .bootstrap(&["127.0.0.1:1"])
            .cache(cache)
    });
    let signer = pubky::Pubky::with_client(client.build().unwrap()).signer(identity.clone());

    let account = Arc::new(Mutex::new(Account {
        grants: grants
            .iter()
            .map(|(client_id, capabilities)| GrantInfo {
                grant_id: pubky::GrantId::generate(),
                client_id: client_id.to_string(),
                capabilities: capabilities.to_string(),
                issued_at: 0,
                expires_at: u64::MAX,
            })
            .collect(),
        ..Account::default()
    }));
    let (state, user) = (account.clone(), identity.public_key());
    let tls = tokio_rustls::TlsAcceptor::from(Arc::new(homeserver.to_rpk_rustls_server_config()));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut stream = tls.accept(stream).await.unwrap();
            let (head, _) = read_request(&mut stream).await;
            let (status, body) = state.lock().unwrap().answer(&user, &head);
            let mut reply = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\
                 set-cookie: {}=session\r\n\r\n",
                body.len(),
                user.z32()
            )
            .into_bytes();
            reply.extend(body);
            stream.write_all(&reply).await.unwrap();
            let _ = stream.shutdown().await;
        }
    });
    (signer, account)
}

#[test]
fn a_grant_names_a_path_only_exactly() {
    for (capabilities, named) in [
        ("/pub/pubky-dispatch/v1/apps/app.json:rw", true),
        ("/pub/pubky-dispatch/v1/apps/app.json:r", true),
        ("/pub/pubky-dispatch/v1/apps/app.json:w", true),
        // An action of a later version.
        ("/pub/pubky-dispatch/v1/apps/app.json:rwx", true),
        // The app's record beside its own backup folder.
        (
            "/priv/pubky-dispatch/v1/apps/app/:rw,/pub/pubky-dispatch/v1/apps/app.json:rw",
            true,
        ),
        // Root, and folders above the path.
        ("/:rw", false),
        ("/pub/:rw", false),
        (
            "/pub/pubky-dispatch/v1/:rw,/priv/pubky-dispatch/v1/signer-backup.json:rw",
            false,
        ),
        // Other paths that look alike.
        ("/pub/pubky-dispatch/v1/apps/app.json/:rw", false),
        ("/pub/pubky-dispatch/v1/apps/app.json2:rw", false),
        ("/priv/pubky-dispatch/v1/apps/app.json:rw", false),
        ("", false),
    ] {
        assert_eq!(names_path(capabilities, APP), named, "{capabilities}");
    }
}

#[tokio::test]
async fn ending_the_grants_of_a_path_keeps_all_others_and_leaves_no_session() {
    let (signer, account) = account(&[
        ("app", &format!("{APP}:rw")),
        ("wallet.root", "/:rw"),
        ("wallet.folder", "/pub/pubky-dispatch/v1/:rw"),
        ("app.read", &format!("{APP}:r")),
        ("other.app", "/pub/pubky-dispatch/v1/apps/other.json:rw"),
        ("app.write", &format!("{APP}:w")),
        (
            "app.backup",
            &format!("{APP}:rw,/priv/pubky-dispatch/v1/apps/app/:rw"),
        ),
    ])
    .await;

    assert_eq!(revoke_grants_for_path(&signer, APP).await.unwrap(), 4);
    {
        let mut account = account.lock().unwrap();
        assert_eq!(
            account.clients(),
            ["wallet.root", "wallet.folder", "other.app"]
        );
        assert!(!account.signed_in);
        account.requests.clear();
    }

    assert_eq!(revoke_grants_for_path(&signer, APP).await.unwrap(), 0);
    // A cookie sign-in, so the call added no grant of its own.
    assert_eq!(
        account.lock().unwrap().requests,
        [
            "POST /session",
            "GET /auth/grant/sessions",
            "DELETE /session"
        ]
    );
}

#[tokio::test]
async fn a_grant_that_fails_to_end_stops_no_other_and_fails_the_call() {
    let app = format!("{APP}:rw");
    let (signer, account) = account(&[("first", &app), ("second", &app), ("third", &app)]).await;
    account.lock().unwrap().refusals.insert("second", 503);

    let result = revoke_grants_for_path(&signer, APP).await;
    assert!(
        matches!(&result, Err(PubkyError::Transport { reason }) if reason.contains("503")),
        "{result:?}"
    );
    {
        let mut account = account.lock().unwrap();
        assert_eq!(account.clients(), ["second"]);
        assert!(!account.signed_in);
        account.refusals.clear();
    }

    assert_eq!(revoke_grants_for_path(&signer, APP).await.unwrap(), 1);
    assert_eq!(revoke_grants_for_path(&signer, APP).await.unwrap(), 0);
}

#[tokio::test]
async fn a_sign_out_that_fails_for_a_moment_is_tried_again() {
    let (signer, account) = account(&[("app", &format!("{APP}:rw"))]).await;
    account.lock().unwrap().failing_sign_outs = 1;
    assert_eq!(revoke_grants_for_path(&signer, APP).await.unwrap(), 1);
    {
        let mut account = account.lock().unwrap();
        assert!(!account.signed_in);
        account.requests.clear();
        // One that keeps failing is left after three tries.
        account.failing_sign_outs = usize::MAX;
    }

    assert_eq!(revoke_grants_for_path(&signer, APP).await.unwrap(), 0);
    let requests = &account.lock().unwrap().requests;
    let sign_outs = requests.iter().filter(|r| *r == "DELETE /session");
    assert_eq!(sign_outs.count(), 3);
}

#[tokio::test]
async fn ending_grants_refuses_root_and_paths_no_grant_can_name() {
    let (signer, account) = account(&[("wallet.root", "/:rw")]).await;
    for path in ["/", "", "pub/app.json", "/pub/../app.json", "/pub/app:rw"] {
        assert!(
            matches!(
                revoke_grants_for_path(&signer, path).await,
                Err(PubkyError::InvalidInput { .. })
            ),
            "{path}"
        );
    }
    assert!(account.lock().unwrap().requests.is_empty());
    assert!(matches!(
        pubky_revoke_grants_for_path("not a key".into(), APP.into()).await,
        Err(PubkyError::KeyError { .. })
    ));
}

/// Canonical paths from few segments, so that two often agree.
const SCOPE: &str = r"/|(/(pub|priv|app|app\.json)){1,3}/?";

proptest! {
    #[test]
    fn a_grant_names_a_path_exactly_when_one_scope_equals_it(
        capabilities in proptest::collection::vec((SCOPE, "r|w|rw|e|rwe"), 0..5),
        other in SCOPE,
    ) {
        let listed: Vec<Capability> = capabilities
            .iter()
            .map(|(scope, actions)| format!("{scope}:{actions}").parse().unwrap())
            .collect();
        let listed = Capabilities::from(listed).to_string();
        for path in capabilities.iter().map(|(scope, _)| scope).chain([&other]) {
            let named = capabilities.iter().any(|(scope, _)| scope == path);
            prop_assert_eq!(names_path(&listed, path), named, "{} in {}", path, listed);
        }
    }

    #[test]
    fn a_link_is_accepted_only_for_the_one_claim_it_announces(
        parameter in "[A-Za-z0-9_.-]{1,64}",
        claim_type in "[A-Za-z0-9_.-]{1,128}",
        other in "[A-Za-z0-9_.-]{1,128}",
    ) {
        let relay = "https://relay.example/inbox";
        let base = shop_url(relay);
        // A name the link already uses cannot announce another claim.
        let taken = url::Url::parse(&base).unwrap();
        prop_assume!(taken.query_pairs().all(|(name, _)| name != parameter));
        let announcing = |value: &str| format!("{base}&{parameter}={value}");
        let parse = |link: &str| parse_companion_request(link, &parameter, &claim_type);
        let refused = |link: &str| {
            matches!(parse(link), Err(PubkyCompanionClaimError::InvalidAuthUrl { .. }))
        };

        let link = announcing(&claim_type);
        let request = parse(&link).map_err(|e| TestCaseError::fail(format!("{e}: {link}")))?;
        prop_assert_eq!(request.relay.as_str(), relay);
        prop_assert_eq!(*request.secret, SECRET);

        for changed in [&other, &format!("{claim_type}x"), &claim_type[1..].to_string()] {
            if *changed != claim_type {
                prop_assert!(refused(&announcing(changed)), "{}", changed);
            }
        }
        for second in [&claim_type, &other] {
            let twice = format!("{link}&{parameter}={second}");
            prop_assert!(refused(&twice), "{}", twice);
        }
    }
}
