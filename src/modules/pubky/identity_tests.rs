//! Tests for the identity code ported from Paykit v0.1.

use sha2::{Digest, Sha256};

use super::companion_claim::{derive_channel_id, encode_signed_claim};
use super::grant::{covers, parse_capabilities, same_permissions};
use super::keys::keypair_from_hex;
use super::profile_json::{merge_pubky_profile_json, parse_pubky_profile_json, SocialVersion};
use super::*;

// Produced by Paykit v0.1's own derivation (paykit-rs e933f9cb) for these
// mnemonics. A change here changes every user's Pubky identity.
const ABANDON_MNEMONIC: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
const ABANDON_SECRET: &str = "5eb00bbddcf069084889a8ab9155568165f5c453ccb85e70811aaed6f6da5fc1";
const ABANDON_PUBLIC: &str = "aihfhgdfshrj8nz9ofo7khayc1mgcqa4wrrdjahs5tmgo4pna3iy";
const LEGAL_MNEMONIC: &str =
    "legal winner thank year wave sausage worth useful legal winner thank yellow";
const LEGAL_SECRET: &str = "878386efb78845b3355bd15ea4d39ef97d179cb712b77d5c12b6be415fffeffe";
const LEGAL_PUBLIC: &str = "a53kaica1hg81a3znuj6szbw469h84jpwsg8gifuxgmpujfx8k3y";

#[test]
fn mnemonic_derivation_matches_paykit_v01() {
    for (mnemonic, secret, public) in [
        (ABANDON_MNEMONIC, ABANDON_SECRET, ABANDON_PUBLIC),
        (LEGAL_MNEMONIC, LEGAL_SECRET, LEGAL_PUBLIC),
    ] {
        let derived = pubky_secret_key_from_mnemonic(mnemonic.into()).unwrap();
        assert_eq!(derived, secret);
        assert_eq!(pubky_public_key_from_secret(derived).unwrap(), public);
    }
    assert_eq!(
        normalize_pubky_public_key(ABANDON_PUBLIC.into()).unwrap(),
        format!("pubky{ABANDON_PUBLIC}")
    );
}

#[test]
fn mnemonic_derivation_rejects_invalid_phrase() {
    let wrong_checksum = ABANDON_MNEMONIC.replace("about", "abandon");
    assert!(pubky_secret_key_from_mnemonic(wrong_checksum).is_err());
}

#[test]
fn public_key_forms_round_trip() {
    let app_key = format!("pubky{ABANDON_PUBLIC}");
    assert_eq!(
        raw_pubky_public_key(app_key.clone()).unwrap(),
        ABANDON_PUBLIC
    );
    assert_eq!(
        redacted_pubky_public_key(ABANDON_PUBLIC.into()).unwrap(),
        "pubkyaihfhg...pna3iy"
    );
    let bytes = pubky_public_key_to_bytes(app_key).unwrap();
    assert_eq!(bytes.len(), 32);
    assert_eq!(pubky_public_key_from_bytes(bytes).unwrap(), ABANDON_PUBLIC);
    assert!(pubky_public_key_from_bytes(vec![0; 31]).is_err());
    assert!(normalize_pubky_public_key("pubkynotakey".into()).is_err());
}

#[test]
fn directory_capability_covers_paths_under_it() {
    let held = parse_capabilities("/pub/pubky.app/:rw").unwrap();
    assert!(covers(
        &held,
        &parse_capabilities("/pub/pubky.app/profile.json:r").unwrap()
    ));
    assert!(!covers(
        &held,
        &parse_capabilities("/pub/social/v1/profile.json:r").unwrap()
    ));
    let read_only = parse_capabilities("/pub/pubky.app/:r").unwrap();
    assert!(!covers(
        &read_only,
        &parse_capabilities("/pub/pubky.app/profile.json:rw").unwrap()
    ));
    // Each action may come from a different scope above the path.
    let split = parse_capabilities("/pub/:r,/pub/pubky.app/:w").unwrap();
    assert!(covers(
        &split,
        &parse_capabilities("/pub/pubky.app/:rw").unwrap()
    ));
}

#[test]
fn capability_sets_compare_by_permissions_not_order() {
    let a = parse_capabilities("/pub/pubky.app/:rw,/pub/paykit.app/:r").unwrap();
    let b = parse_capabilities("/pub/paykit.app/:r,/pub/pubky.app/:rw").unwrap();
    assert!(same_permissions(&a, &b));
    let more = parse_capabilities("/pub/pubky.app/:rw,/pub/paykit.app/:rw").unwrap();
    assert!(!same_permissions(&a, &more));
}

#[test]
fn profile_merge_keeps_other_apps_keys() {
    let stored = br#"{"name":"Satoshi","bio":"old","status":"away","x-other":1}"#;
    let update = PubkyProfileUpdate {
        bio: Some(String::new()),
        image: Some("pubky://aihfhgdfshrj8nz9ofo7khayc1mgcqa4wrrdjahs5tmgo4pna3iy/pub/pubky.app/files/0034A".into()),
        ..Default::default()
    };
    let merged = merge_pubky_profile_json(Some(stored), &update, SocialVersion::V0).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&merged).unwrap();
    assert_eq!(json["name"], "Satoshi");
    assert_eq!(json["status"], "away");
    assert_eq!(json["x-other"], 1);
    assert!(json.get("bio").is_none());
    let profile = parse_pubky_profile_json(&merged).unwrap();
    assert!(profile.image.is_some());
}

#[test]
fn profile_merge_rejects_invalid_names() {
    for name in ["ab", "[DELETED]"] {
        let update = PubkyProfileUpdate {
            name: Some(name.into()),
            ..Default::default()
        };
        assert!(merge_pubky_profile_json(None, &update, SocialVersion::V0).is_err());
    }
    // A new profile needs a name.
    assert!(
        merge_pubky_profile_json(None, &PubkyProfileUpdate::default(), SocialVersion::V0).is_err()
    );
}

#[test]
fn migration_flag_picks_social_version() {
    assert_eq!(SocialVersion::from_migration_flag(None), SocialVersion::V0);
    assert_eq!(
        SocialVersion::from_migration_flag(Some(br#"{"transform_rev":2}"#)),
        SocialVersion::V0
    );
    assert_eq!(
        SocialVersion::from_migration_flag(Some(br#"{"transform_rev":3}"#)),
        SocialVersion::V1
    );
    // Other fields are skipped; a missing, null or non-integer revision is v0.
    assert_eq!(
        SocialVersion::from_migration_flag(Some(br#"{"paths":["/a","/b"],"transform_rev":4}"#)),
        SocialVersion::V1
    );
    for flag in [
        &br#"{"paths":[]}"#[..],
        br#"{"transform_rev":null}"#,
        br#"{"transform_rev":"3"}"#,
        br#"{"transform_rev":-3}"#,
        b"[3]",
        b" [3, 1]",
        b"not json",
    ] {
        assert_eq!(
            SocialVersion::from_migration_flag(Some(flag)),
            SocialVersion::V0
        );
    }
}

#[test]
fn companion_claim_is_signed_over_its_domain() {
    let keypair = keypair_from_hex(ABANDON_SECRET).unwrap();
    let secret = [7u8; 32];
    let claim = PubkyAuthCompanionClaim {
        query_parameter: "bitkit".into(),
        claim_type: "bitkit".into(),
        unsigned_payload: b"payload".to_vec(),
    };
    let signed = encode_signed_claim(&claim, &secret, &keypair);

    let mut signable = b"bitkit|bitkit|".to_vec();
    signable.extend_from_slice(&Sha256::digest(secret));
    signable.extend_from_slice(b"payload");
    let mut expected = b"payload".to_vec();
    expected.extend_from_slice(&keypair.sign(&signable).to_bytes());
    assert_eq!(signed, expected);

    let channel = derive_channel_id("bitkit", &secret);
    assert_eq!(channel, derive_channel_id("bitkit", &secret));
    assert_ne!(channel, derive_channel_id("other", &secret));
}

fn server_error(status: u16, message: &str) -> pubky::Error {
    pubky::Error::Request(pubky::errors::RequestError::Server {
        status: pubky::StatusCode::from_u16(status).unwrap(),
        message: message.into(),
    })
}

#[test]
fn only_refused_signup_codes_count_as_rejections() {
    use super::grant::is_signup_code_rejection;
    assert!(is_signup_code_rejection(&server_error(
        400,
        "Token required"
    )));
    assert!(is_signup_code_rejection(&server_error(
        401,
        "Token already used"
    )));
    // Same statuses for clock skew or a failed proof: a new code cannot fix them.
    assert!(!is_signup_code_rejection(&server_error(
        401,
        "Invalid signature"
    )));
    assert!(!is_signup_code_rejection(&server_error(
        400,
        "Timestamp out of range"
    )));
    assert!(!is_signup_code_rejection(&server_error(
        500,
        "Token required"
    )));
}

#[tokio::test]
async fn grant_auth_url_carries_client_id_and_canonical_caps() {
    let caps = pubky::Capabilities::try_from("/pub/example.app/:rw").unwrap();
    let flow = pubky::PubkyGrantAuthFlow::builder(
        &caps,
        pubky::AuthFlowKind::signin(),
        pubky::ClientId::new("example.app").unwrap(),
    )
    .approval_format(pubky::deep_links::GrantApprovalFormat::BareGrant)
    .start()
    .unwrap();
    let url = flow.authorization_url().to_string();

    let details = parse_pubky_auth_url(url.clone()).unwrap();
    assert!(matches!(details.kind, PubkyAuthKind::Signin));
    assert_eq!(details.capabilities, "/pub/example.app/:rw");
    assert_eq!(details.client_id.as_deref(), Some("example.app"));

    // A parameter named twice could mean different things to the requester.
    let doubled = format!("{url}&caps=/pub/other.app/:rw");
    assert!(parse_pubky_auth_url(doubled).is_err());
}

#[tokio::test]
async fn the_cookie_approval_refuses_a_grant_request() {
    let key = "kng3psdw3pmrofbt4ggxszqm1m79mabuh6gm3o363g1ersqyruoo";
    let params = format!(
        "caps=%2Fpub%2Fexample.app%2F%3Arw&relay=https%3A%2F%2Fhttprelay.pubky.app%2Finbox\
         &cid=example.app&cpk={key}&secret=aNjvx7TVwk6OCKpZHGpuaaKbHsjM5GsV7Uqg84jKjbc"
    );
    let secret = hex::encode(pubky::Keypair::random().secret());
    for url in [
        format!("pubkyauth://signin_grant?{params}"),
        format!("pubkyauth://signup_grant?{params}&hs={key}"),
    ] {
        let result = crate::approve_pubky_auth(url.clone(), secret.clone()).await;
        assert!(
            matches!(result, Err(PubkyError::InvalidInput { .. })),
            "{url}: {result:?}"
        );
    }
}

/// Tests that start grant requests share the process-wide Pubky client, whose
/// relay one of them swaps for a local one.
static CLIENT_CONFIG: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Point the shared client at a local relay until the returned task is
/// aborted. With `reply`, the relay answers every request with it; without,
/// it accepts requests and never answers.
async fn local_relay(reply: Option<&'static str>) -> tokio::task::JoinHandle<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_url = format!("http://{}/inbox/", relay.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((mut stream, _)) = relay.accept().await {
            match reply {
                Some(reply) => {
                    let mut request = [0u8; 4096];
                    let _ = stream.read(&mut request).await;
                    let _ = stream.write_all(reply.as_bytes()).await;
                }
                None => open.push(stream),
            }
        }
    });
    pubky_configure_client(PubkyClientConfig {
        auth_relay_url: Some(relay_url),
        ..PubkyClientConfig::default()
    })
    .await
    .unwrap();
    task
}

async fn default_relay(relay: tokio::task::JoinHandle<()>) {
    relay.abort();
    pubky_configure_client(PubkyClientConfig::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn grant_auth_request_restarts_as_the_same_request() {
    let _client = CLIENT_CONFIG.lock().await;
    let relay = local_relay(None).await;
    let caps = "/pub/paykit.app/:rw".to_string();
    let first = pubky_start_grant_auth(caps.clone(), "bitkit.to".into(), None, None)
        .await
        .unwrap();
    assert_eq!(first.client_key.len(), 32);
    assert_eq!(first.auth_secret.len(), 32);
    let details = parse_pubky_auth_url(first.auth_url.clone()).unwrap();
    assert_eq!(details.capabilities, caps);
    assert_eq!(details.client_id.as_deref(), Some("bitkit.to"));

    // Still open: the same request comes back, so only one flow polls the relay.
    let open = pubky_start_grant_auth(
        caps.clone(),
        "bitkit.to".into(),
        Some(first.client_secret_key.clone()),
        Some(first.auth_secret.clone()),
    )
    .await
    .unwrap();
    assert_eq!(open.request_id, first.request_id);
    // Another request on the same secret would poll the same relay inbox.
    assert!(pubky_start_grant_auth(
        "/pub/other.app/:rw".into(),
        "bitkit.to".into(),
        Some(first.client_secret_key.clone()),
        Some(first.auth_secret.clone()),
    )
    .await
    .is_err());
    assert!(pubky_cancel_grant_auth(first.request_id.clone()).await);

    let again = pubky_start_grant_auth(
        caps.clone(),
        "bitkit.to".into(),
        Some(first.client_secret_key.clone()),
        Some(first.auth_secret.clone()),
    )
    .await
    .unwrap();
    assert_eq!(again.auth_url, first.auth_url);
    assert_eq!(again.client_key, first.client_key);
    assert_ne!(again.request_id, first.request_id);
    assert!(pubky_cancel_grant_auth(again.request_id).await);

    // Half a stored request is refused rather than silently replaced.
    assert!(
        pubky_start_grant_auth(caps, "bitkit.to".into(), None, Some(first.auth_secret))
            .await
            .is_err()
    );
    default_relay(relay).await;
}

#[tokio::test]
async fn grant_request_starts_over_after_its_relay_failed() {
    let _client = CLIENT_CONFIG.lock().await;
    let relay = local_relay(Some(
        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    ))
    .await;
    let caps = "/pub/paykit.app/:rw".to_string();
    let first = pubky_start_grant_auth(caps.clone(), "bitkit.to".into(), None, None)
        .await
        .unwrap();
    // The failed wait ends the request, so starting it again starts it over.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let again = loop {
        let again = pubky_start_grant_auth(
            caps.clone(),
            "bitkit.to".into(),
            Some(first.client_secret_key.clone()),
            Some(first.auth_secret.clone()),
        )
        .await
        .unwrap();
        if again.request_id != first.request_id {
            break again;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the relay failure never ended the request"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    assert_eq!(again.auth_url, first.auth_url);
    // Every await returns the kept result, until the request is cancelled.
    for _ in 0..2 {
        let result = pubky_await_grant_auth(again.request_id.clone(), 30).await;
        assert!(matches!(result, Err(PubkyError::Transport { .. })));
    }
    assert!(pubky_cancel_grant_auth(again.request_id.clone()).await);
    let result = pubky_await_grant_auth(again.request_id, 5).await;
    assert!(matches!(result, Err(PubkyError::InvalidInput { .. })));
    default_relay(relay).await;
}

#[tokio::test]
async fn a_restart_keeps_a_received_approval_that_failed() {
    let _client = CLIENT_CONFIG.lock().await;
    // The relay hands out a message that is no approval for this request.
    let relay = local_relay(Some(
        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd",
    ))
    .await;
    let caps = "/pub/paykit.app/:rw".to_string();
    let first = pubky_start_grant_auth(caps.clone(), "bitkit.to".into(), None, None)
        .await
        .unwrap();
    let result = pubky_await_grant_auth(first.request_id.clone(), 30).await;
    assert!(matches!(result, Err(PubkyError::AuthFailed { .. })));
    // Starting it again returns the same request, whose next await still
    // tells the app to start a new one.
    let again = pubky_start_grant_auth(
        caps,
        "bitkit.to".into(),
        Some(first.client_secret_key.clone()),
        Some(first.auth_secret.clone()),
    )
    .await
    .unwrap();
    assert_eq!(again.request_id, first.request_id);
    let result = pubky_await_grant_auth(again.request_id.clone(), 5).await;
    assert!(matches!(result, Err(PubkyError::AuthFailed { .. })));
    assert!(pubky_cancel_grant_auth(again.request_id).await);
    default_relay(relay).await;
}

#[tokio::test]
async fn a_cut_off_relay_answer_leaves_a_grant_request_retryable() {
    let _client = CLIENT_CONFIG.lock().await;
    // The relay promises more body than it sends, so reading it fails with no
    // URL, before any acknowledgement.
    let relay = local_relay(Some(
        "HTTP/1.1 200 OK\r\nContent-Length: 64\r\nConnection: close\r\n\r\nabcd",
    ))
    .await;
    let request =
        pubky_start_grant_auth("/pub/paykit.app/:rw".into(), "bitkit.to".into(), None, None)
            .await
            .unwrap();
    let result = pubky_await_grant_auth(request.request_id.clone(), 30).await;
    assert!(
        matches!(result, Err(PubkyError::Transport { .. })),
        "{result:?}"
    );
    pubky_cancel_grant_auth(request.request_id).await;
    default_relay(relay).await;
}

#[tokio::test]
async fn failed_restores_and_sign_outs_leave_no_session_slot() {
    // Configuring the client clears every slot.
    let _client = CLIENT_CONFIG.lock().await;
    use super::client::{forget_session, has_session_slot, session_slot};
    let secret = "not-a-session-secret-slot-test";
    assert!(pubky_session_put(secret.into(), "/pub/x".into(), vec![1])
        .await
        .is_err());
    assert!(!has_session_slot(secret));
    drop(session_slot(secret));
    assert!(has_session_slot(secret));
    forget_session(secret).await;
    assert!(!has_session_slot(secret));
    // Forgetting an unknown secret adds no slot.
    forget_session(secret).await;
    assert!(!has_session_slot(secret));
}

#[test]
fn only_a_session_rejection_repeats_a_session_call() {
    use super::client::may_be_dead_session;
    use super::session::session_error;
    let write = |reason| PubkyError::WriteFailed { reason };
    for status in [401, 403] {
        let err = session_error(server_error(status, ""), write);
        assert!(matches!(err, PubkyError::Identity { .. }));
        assert!(may_be_dead_session(&err));
    }
    let err = session_error(server_error(500, ""), write);
    assert!(matches!(err, PubkyError::WriteFailed { .. }));
    assert!(!may_be_dead_session(&err));
    assert!(!may_be_dead_session(&PubkyError::transport("lost")));
}

#[test]
fn a_failed_session_read_keeps_refusals_apart_and_hides_the_answer() {
    use super::client::may_be_dead_session;
    use super::session::session_read_error;
    let body = "/priv/pubky-dispatch/v1/signer-backup.json secret";
    for status in [401, 403] {
        let err = session_read_error("read", server_error(status, body));
        assert!(matches!(err, PubkyError::Identity { .. }), "{err:?}");
        assert!(may_be_dead_session(&err));
    }
    for status in [408, 429, 500, 503] {
        let err = session_read_error("read", server_error(status, body));
        assert!(matches!(err, PubkyError::Transport { .. }), "{err:?}");
    }
    let err = session_read_error("read", server_error(400, body));
    assert!(matches!(err, PubkyError::FetchFailed { .. }), "{err:?}");
    assert!(!format!("{err:?}").contains("priv"), "{err:?}");
}

#[test]
fn a_session_read_refuses_paths_pubky_would_encode_twice() {
    use super::session::plain_session_path;
    assert!(plain_session_path("/priv/pubky-dispatch/v1/signer-backup.json").is_ok());
    for path in [
        "/priv/signer backup",
        "/priv/signer%20backup",
        "/priv/naïve",
    ] {
        let err = plain_session_path(path).unwrap_err();
        assert!(
            matches!(err, PubkyError::InvalidInput { .. }),
            "{path}: {err:?}"
        );
    }
}

#[test]
fn a_failed_grant_renewal_never_reads_as_a_missing_file() {
    use super::session::grant_refresh_error;
    for status in [401, 403, 404] {
        let err = grant_refresh_error(server_error(status, "UserNotFound"));
        assert!(matches!(err, PubkyError::Identity { .. }), "{err:?}");
    }
    let err = grant_refresh_error(server_error(503, ""));
    assert!(matches!(err, PubkyError::Transport { .. }), "{err:?}");
}

#[tokio::test]
async fn grant_auth_refuses_encryption_key_capabilities() {
    let result =
        pubky_start_grant_auth("/priv/example/:e".into(), "bitkit.to".into(), None, None).await;
    assert!(matches!(
        result,
        Err(PubkyError::InvalidCapabilities { .. })
    ));
    let result = pubky_grant_sign_in(
        ABANDON_SECRET.into(),
        "bitkit.to".into(),
        "/priv/example/:e".into(),
    )
    .await;
    assert!(matches!(
        result,
        Err(PubkyError::InvalidCapabilities { .. })
    ));
}

#[tokio::test]
async fn grant_auth_await_checks_its_input_and_stops_on_cancel() {
    let _client = CLIENT_CONFIG.lock().await;
    // A relay that accepts the poll and never answers keeps the await waiting
    // until the cancel, with no network.
    let held = local_relay(None).await;

    assert!(pubky_await_grant_auth("unknown".into(), 5).await.is_err());
    assert!(!pubky_cancel_grant_auth("unknown".into()).await);
    let caps = "/pub/paykit.app/:rw".to_string();
    let client_secret_key = hex::encode([7u8; 32]);
    let short = pubky_start_grant_auth(
        caps.clone(),
        "bitkit.to".into(),
        Some(client_secret_key),
        Some(vec![1; 31]),
    )
    .await;
    assert!(
        matches!(short, Err(PubkyError::InvalidInput { reason }) if reason.contains("32 bytes"))
    );

    let request = pubky_start_grant_auth(caps, "bitkit.to".into(), None, None)
        .await
        .unwrap();
    for timeout in [0, 601] {
        assert!(pubky_await_grant_auth(request.request_id.clone(), timeout)
            .await
            .is_err());
    }
    // A timed-out or dropped await leaves the request open for the next one.
    let timed_out = pubky_await_grant_auth(request.request_id.clone(), 1).await;
    assert!(matches!(timed_out, Err(PubkyError::Transport { .. })));
    // Through the exported call, whose task runs on after its caller is gone.
    let dropped = tokio::spawn(crate::pubky_await_grant_auth(
        request.request_id.clone(),
        60,
    ));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    dropped.abort();
    let waiting = tokio::spawn(pubky_await_grant_auth(request.request_id.clone(), 60));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    // While awaited, the same secret with other capabilities is still refused,
    // and with the same ones the awaited request comes back.
    let other = pubky_start_grant_auth(
        "/pub/other.app/:rw".into(),
        "bitkit.to".into(),
        Some(request.client_secret_key.clone()),
        Some(request.auth_secret.clone()),
    )
    .await;
    assert!(matches!(other, Err(PubkyError::InvalidInput { .. })));
    let same = pubky_start_grant_auth(
        request.capabilities.clone(),
        "bitkit.to".into(),
        Some(request.client_secret_key.clone()),
        Some(request.auth_secret.clone()),
    )
    .await
    .unwrap();
    assert_eq!(same.request_id, request.request_id);
    assert!(pubky_cancel_grant_auth(request.request_id.clone()).await);
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
        .await
        .expect("cancel ends the await")
        .unwrap();
    assert!(matches!(result, Err(PubkyError::Refused { .. })));
    assert!(!pubky_cancel_grant_auth(request.request_id).await);

    default_relay(held).await;
}

/// A stored grant secret expiring at `exp` (Unix seconds), built offline.
fn offline_grant_secret(exp: u64) -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    let user = pubky::Keypair::random();
    let client = pubky::Keypair::random();
    let claims = pubky::GrantClaims {
        iss: user.public_key(),
        client_id: pubky::ClientId::new("bitkit.to").unwrap(),
        caps: vec![pubky::Capability::root()],
        cnf: client.public_key(),
        jti: pubky::GrantId::generate(),
        iat: 1,
        exp,
    };
    format!(
        "pubky-grant-credential-v1:{}:{}:{}",
        pubky::Keypair::random().public_key().z32(),
        URL_SAFE_NO_PAD.encode(client.secret()),
        claims.sign(&user, pubky::GRANT_JWS_TYP),
    )
}

#[test]
fn an_expired_grant_signs_out_with_a_proof_for_its_homeserver() {
    use super::grant::proof_logout_body;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    let secret = offline_grant_secret(2);
    let grant_jws = secret.split(':').nth(3).unwrap();
    let grant = pubky::GrantClaims::decode(grant_jws).unwrap();
    let homeserver = pubky::Keypair::random().public_key();
    let (owner, body) = proof_logout_body(&secret, &homeserver).unwrap();
    assert_eq!(owner, grant.iss);
    assert_eq!(body["grant"], grant_jws);
    let pop = body["pop"].as_str().unwrap();
    let payload = URL_SAFE_NO_PAD
        .decode(pop.split('.').nth(1).unwrap())
        .unwrap();
    let claims: pubky::PopProofClaims = serde_json::from_slice(&payload).unwrap();
    assert_eq!(claims.aud, homeserver);
    assert_eq!(claims.gid, grant.jti);
    assert!(proof_logout_body("pubky-grant-credential-v1:x", &homeserver).is_err());
}

#[test]
fn a_refused_proof_logout_is_retryable_only_for_passing_failures() {
    use super::grant::proof_logout_failure;
    for status in [408, 429, 500, 503] {
        assert!(matches!(
            proof_logout_failure(status, "revoke"),
            PubkyError::Transport { .. }
        ));
    }
    for status in [400, 403, 404] {
        assert!(matches!(
            proof_logout_failure(status, "revoke"),
            PubkyError::Identity { .. }
        ));
    }
}

#[test]
fn a_sign_out_counts_an_ended_grant_only_from_its_whole_answer() {
    use super::grant::names_an_ended_grant;
    let message = super::grant::INACTIVE_GRANT_MESSAGES[0];
    assert!(names_an_ended_grant(message.as_bytes(), true));
    assert!(names_an_ended_grant(
        format!(" {message}\n").as_bytes(),
        true
    ));
    // Cut off before the end of the answer.
    assert!(!names_an_ended_grant(message.as_bytes(), false));
    // Past the limit, even when it trims to the message.
    let long = format!("{message}{}", " ".repeat(300));
    assert!(!names_an_ended_grant(long.as_bytes(), true));
    assert!(!names_an_ended_grant(b"Unauthorized", true));
}

#[tokio::test]
async fn a_cancelled_session_call_leaves_no_slot() {
    // Configuring the client clears every slot.
    let _client = CLIENT_CONFIG.lock().await;
    use super::client::{has_session_slot, in_slot};
    let secret = "cancelled-session-call-slot-test";
    // Like the session calls, it holds the slot and its lock while it waits.
    let call = in_slot(secret, |slot| async move {
        let _cached = slot.lock().await;
        std::future::pending::<()>().await;
        Ok(())
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), call)
            .await
            .is_err()
    );
    assert!(!has_session_slot(secret));
}

#[tokio::test]
async fn an_ended_grant_request_keeps_a_session_a_call_is_using() {
    // Configuring the client clears every slot.
    let _client = CLIENT_CONFIG.lock().await;
    use super::client::{forget_idle_session, has_session_slot, session_slot};
    use std::sync::Arc;
    let secret = offline_grant_secret(u64::MAX / 2);
    let credential = pubky::GrantCredential::from_shared_secret(&secret).unwrap();
    let session = Arc::new(pubky::PubkySession::from_grant_credential(
        pubky::PubkyHttpClient::new().unwrap(),
        credential,
    ));
    *session_slot(&secret).lock().await = Some(session.clone());
    // A running call holds the session, so it stays cached.
    forget_idle_session(&secret).await;
    assert!(session_slot(&secret).lock().await.is_some());
    // Once the call ends, it leaves.
    drop(session);
    forget_idle_session(&secret).await;
    assert!(!has_session_slot(&secret));
}

#[tokio::test]
async fn a_locally_expired_grant_still_goes_to_the_homeserver() {
    use super::grant::{is_inactive_grant, is_locally_expired_grant};
    use pubky::errors::AuthError;
    // pubky's own refusal of an expired stored grant, which it gives before
    // any request, so a reworded message fails here.
    let secret = offline_grant_secret(2);
    let expired = match pubky::Pubky::new().unwrap().restore_session(&secret).await {
        Err(e) => e,
        Ok(_) => panic!("an expired grant restored"),
    };
    assert!(is_locally_expired_grant(&expired), "{expired}");
    // Only the homeserver's answer counts as a grant already gone.
    assert!(!is_inactive_grant(&expired));
    assert!(is_inactive_grant(&server_error(401, "Grant has expired")));
    let other = pubky::Error::Authentication(AuthError::Validation("bad grant".into()));
    assert!(!is_locally_expired_grant(&other));
}

#[test]
fn homeserver_info_errors_leave_out_its_text() {
    use super::grant::offers_proof_logout_in;
    assert!(offers_proof_logout_in(br#"{"features":["grant-proof-logout"]}"#, "info").unwrap());
    assert!(!offers_proof_logout_in(br#"{"version":"0.16"}"#, "info").unwrap());
    match offers_proof_logout_in(br#"{"features":"EVIL"}"#, "info") {
        Err(PubkyError::Identity { reason }) => {
            assert_eq!(reason, "info: invalid response");
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn republish_picks_the_newest_identity_record() {
    use super::grant::newest_identity_packet;
    use pubky::pkarr::errors::ResolveError;
    use pubky::pkarr::{Keypair, SignedPacket, Timestamp};
    let keypair = Keypair::random();
    let packet = |micros: u64| {
        SignedPacket::builder()
            .timestamp(Timestamp::from(micros))
            .sign(&keypair)
            .unwrap()
    };
    let (older, newer) = (packet(1_000_000), packet(2_000_000));

    let picked = newest_identity_packet(Ok(older.clone()), Ok(newer.clone())).unwrap();
    assert_eq!(picked.timestamp(), newer.timestamp());
    let picked = newest_identity_packet(Ok(newer.clone()), Ok(older.clone())).unwrap();
    assert_eq!(picked.timestamp(), newer.timestamp());
    let picked = newest_identity_packet(Err(ResolveError::NotFound), Ok(older.clone())).unwrap();
    assert_eq!(picked.timestamp(), older.timestamp());
    assert!(matches!(
        newest_identity_packet(Err(ResolveError::NotFound), Err(ResolveError::NotFound)),
        Err(ResolveError::NotFound)
    ));
    // A newer record the network reports as invalid is never overwritten.
    assert!(newest_identity_packet(
        Err(ResolveError::InvalidSignedPacket { seq: 3_000_000 }),
        Ok(newer.clone())
    )
    .is_err());
    let picked = newest_identity_packet(
        Err(ResolveError::InvalidSignedPacket { seq: 1_500_000 }),
        Ok(newer.clone()),
    )
    .unwrap();
    assert_eq!(picked.timestamp(), newer.timestamp());
}

#[test]
fn directory_listing_parses_at_most_its_limit() {
    use super::resolve::parse_listing;
    let owner = "o4dksfbqk85ogzdb5osziw6befigbuxmuxkuxq8434q89uj56uyy";
    let body =
        format!("pubky://{owner}/pub/a/one\n\nhttps://_pubky.{owner}/storage/{owner}/pub/a/two\n");
    let entries = parse_listing(body.as_bytes(), 2, "list").unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].path.as_str(), "/pub/a/two");
    assert!(matches!(
        parse_listing(body.as_bytes(), 1, "list"),
        Err(PubkyError::InvalidInput { .. })
    ));
    assert!(parse_listing(b"not a uri\n", 5, "list").is_err());
    assert!(parse_listing(&[0xff, 0xfe], 5, "list").is_err());
    assert!(parse_listing(b"", 5, "list").unwrap().is_empty());
}

#[test]
fn directory_listing_keeps_escaped_segments_escaped_once() {
    use super::resolve::list_url;
    let owner = "o4dksfbqk85ogzdb5osziw6befigbuxmuxkuxq8434q89uj56uyy";
    // Pubky keeps paths percent-encoded: this one is stored as `my%20files`.
    let directory: pubky::PubkyResource = format!("pubky://{owner}/pub/my files/").parse().unwrap();
    assert_eq!(directory.path.as_str(), "/pub/my%20files/");
    let url = list_url(&directory, Some("pubky://x/pub/a b"), 10, "list").unwrap();
    assert_eq!(url.path(), format!("/storage/{owner}/pub/my%20files/"));
    assert!(!url.as_str().contains("%2520"));
}

#[test]
fn a_file_is_as_old_as_its_homeserver_says() {
    use super::resolve::stored_ago;
    use reqwest13::header::{HeaderMap, DATE, LAST_MODIFIED};
    const STORED: &str = "Wed, 23 Dec 2026 13:37:43 GMT";
    for (stored, now, seconds) in [
        (
            Some(STORED),
            Some("Wed, 23 Dec 2026 13:47:43 GMT"),
            Some(600),
        ),
        (
            Some(STORED),
            Some("Thu, 24 Dec 2026 13:37:42 GMT"),
            Some(86_399),
        ),
        (Some(STORED), Some(STORED), Some(0)),
        // The database's clock can be ahead of the server's.
        (Some(STORED), Some("Wed, 23 Dec 2026 13:37:42 GMT"), None),
        (Some(STORED), None, None),
        (None, Some(STORED), None),
        (Some("yesterday"), Some(STORED), None),
        (Some(STORED), Some(""), None),
    ] {
        let headers: HeaderMap = [(LAST_MODIFIED, stored), (DATE, now)]
            .into_iter()
            .filter_map(|(name, value)| Some((name, value?.parse().unwrap())))
            .collect();
        assert_eq!(
            stored_ago(&headers).map(|age| age.as_secs()),
            seconds,
            "{stored:?} {now:?}"
        );
    }
}

#[test]
fn http_errors_leave_a_grant_request_retryable() {
    use super::grant_request::is_relay_failure;
    let relay = url::Url::parse("http://localhost:15412/inbox/").unwrap();
    // A relay's error looks like a homeserver's, a rejection included.
    for status in [400, 401, 403, 404, 429, 502, 503] {
        assert!(is_relay_failure(&server_error(status, ""), Some(&relay)));
    }
}

#[test]
fn identity_record_names_its_homeserver() {
    use super::grant::record_homeserver;
    use pubky::pkarr::dns::rdata::SVCB;
    let user = pubky::Keypair::random();
    let homeserver = pubky::Keypair::random().public_key().z32();
    let packet = pubky::pkarr::SignedPacket::builder()
        .https(
            "_pubky".try_into().unwrap(),
            SVCB::new(0, homeserver.as_str().try_into().unwrap()),
            3600,
        )
        .sign(&user)
        .unwrap();
    assert_eq!(record_homeserver(&packet), Some(homeserver));
    let empty = pubky::pkarr::SignedPacket::builder().sign(&user).unwrap();
    assert_eq!(record_homeserver(&empty), None);
}

#[test]
fn signup_record_check_needs_the_networks_answer() {
    use super::grant::newest_record_for_signup;
    use pubky::pkarr::errors::ResolveError;
    let cached = pubky::pkarr::SignedPacket::builder()
        .sign(&pubky::Keypair::random())
        .unwrap();
    assert!(matches!(
        newest_record_for_signup(Err(ResolveError::NoResponses), Ok(cached.clone())),
        Err(PubkyError::Transport { .. })
    ));
    assert!(
        newest_record_for_signup(Err(ResolveError::NotFound), Ok(cached))
            .unwrap()
            .is_some()
    );
    assert!(
        newest_record_for_signup(Err(ResolveError::NotFound), Err(ResolveError::NotFound))
            .unwrap()
            .is_none()
    );
}

#[test]
fn relay_urls_match_origin_and_inbox_path() {
    use super::grant_request::is_under_relay;
    let relay = url::Url::parse("http://localhost:15412/inbox/").unwrap();
    let poll = url::Url::parse("http://localhost:15412/inbox/abc").unwrap();
    assert!(is_under_relay(&poll, &relay));
    // A local testnet serves the homeserver from the same host.
    let homeserver = url::Url::parse("http://localhost:6286/session").unwrap();
    assert!(!is_under_relay(&homeserver, &relay));
    let other_path = url::Url::parse("http://localhost:15412/link/abc").unwrap();
    assert!(!is_under_relay(&other_path, &relay));
    let sibling = url::Url::parse("http://localhost:15412/inbox2/abc").unwrap();
    assert!(!is_under_relay(&sibling, &relay));
}

#[test]
fn a_public_read_addresses_raw_and_prefixed_keys_as_pubky_resources() {
    let expected: pubky::PubkyResource =
        format!("pubky://{ABANDON_PUBLIC}/pub/pubky.app/profile.json")
            .parse()
            .unwrap();
    for owner in [ABANDON_PUBLIC.to_string(), format!("pubky{ABANDON_PUBLIC}")] {
        let addr = super::profile::public_resource(&owner, "/pub/pubky.app/profile.json").unwrap();
        assert_eq!(addr.parse::<pubky::PubkyResource>().unwrap(), expected);
    }
    // The bare form the reads used before is what the storage parser refuses.
    assert!(format!("{ABANDON_PUBLIC}/pub/pubky.app/profile.json")
        .parse::<pubky::PubkyResource>()
        .is_err());
    assert!(matches!(
        super::profile::public_resource("not-a-key", "/pub/pubky.app/profile.json"),
        Err(PubkyError::KeyError { .. })
    ));
}

#[test]
fn an_approved_signup_runs_only_while_no_record_names_a_homeserver() {
    use super::grant::signup_decision;
    use pubky::pkarr::dns::rdata::SVCB;
    let user = pubky::Keypair::random();
    let requested = pubky::Keypair::random().public_key();
    let naming = |homeserver: &pubky::PublicKey| {
        pubky::pkarr::SignedPacket::builder()
            .https(
                "_pubky".try_into().unwrap(),
                SVCB::new(0, homeserver.z32().as_str().try_into().unwrap()),
                3600,
            )
            .sign(&user)
            .unwrap()
    };
    assert!(signup_decision(None, &requested).unwrap());
    // Another device signed up on the same homeserver meanwhile.
    assert!(!signup_decision(Some(&naming(&requested)), &requested).unwrap());
    // Another device moved the identity meanwhile.
    let other = pubky::Keypair::random().public_key();
    assert!(matches!(
        signup_decision(Some(&naming(&other)), &requested),
        Err(PubkyError::Refused { .. })
    ));
    let empty = pubky::pkarr::SignedPacket::builder().sign(&user).unwrap();
    assert!(matches!(
        signup_decision(Some(&empty), &requested),
        Err(PubkyError::Identity { .. })
    ));
}

#[tokio::test]
async fn a_grant_approval_refuses_a_relay_it_cannot_post_to_before_any_signup() {
    use super::grant::check_relay;
    let relay = |s: &str| url::Url::parse(s).unwrap();
    assert!(check_relay(&relay("https://relay.example/link")).is_ok());
    assert!(check_relay(&relay("http://127.0.0.1:8080/link")).is_ok());
    // The approval fails on its relay before any record lookup or signup,
    // which would need the network.
    let key = "kng3psdw3pmrofbt4ggxszqm1m79mabuh6gm3o363g1ersqyruoo";
    let secret = hex::encode(pubky::Keypair::random().secret());
    for bad in [
        "ftp%3A%2F%2Frelay.example%2Finbox",
        "file%3A%2F%2F%2Ftmp%2Finbox",
    ] {
        let params = format!(
            "caps=%2Fpub%2Fexample.app%2F%3Arw&relay={bad}&cid=example.app&cpk={key}\
             &secret=aNjvx7TVwk6OCKpZHGpuaaKbHsjM5GsV7Uqg84jKjbc"
        );
        for url in [
            format!("pubkyauth://signin_grant?{params}"),
            format!("pubkyauth://signup_grant?{params}&hs={key}"),
        ] {
            let result = super::grant::pubky_approve_grant_auth(
                url.clone(),
                "/pub/example.app/:rw".into(),
                "example.app".into(),
                secret.clone(),
            )
            .await;
            assert!(
                matches!(result, Err(PubkyError::InvalidInput { .. })),
                "{url}: {result:?}"
            );
        }
    }
}
