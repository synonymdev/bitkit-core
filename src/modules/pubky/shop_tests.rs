//! Tests for the calls that connect a shop, against a local stand-in for the
//! relay.

use crypto_secretbox::aead::{Aead, KeyInit};
use crypto_secretbox::XSalsa20Poly1305;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

use super::companion_claim::{derive_channel_id, MAX_COMPANION_MESSAGE_LEN};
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
