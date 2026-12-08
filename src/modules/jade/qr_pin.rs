//! QR PIN unlock: the pinserver exchange for a Jade in QR mode.
//!
//! A locked Jade in QR mode has no wire to the phone, so it shows its usual
//! `auth_user` reply (an `http_request`) as an animated `ur:jade-pin` QR. The
//! phone makes the call and shows the answer back as a `ur:jade-pin` QR for the
//! Jade to scan. The exchange is end to end encrypted between device and
//! pinserver, so the phone only carries bytes; the same rules as the wired
//! exchange in jade-client-rs apply, plus one: anyone can show the phone a QR,
//! so only Blockstream's pinserver hosts are called.

use ciborium::Value;
use jade_client_rs::pinserver::{cbor_to_json, json_to_cbor, PinServerHttp};
use jade_client_rs::JadeError;

use crate::modules::ur::encode_registry_item;

/// The UR type of both QR codes in the exchange.
const JADE_PIN: &str = "jade-pin";

/// Fragment length Blockstream's own QR unlock page and Green use, so each frame
/// stays a small QR the Jade's camera reads easily.
const MAX_FRAGMENT_LENGTH: usize = 50;

/// Upper bound on the whole PIN server call, DNS lookup included.
const HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// The one method the device may name in `on-reply`.
const EXPECTED_ON_REPLY: &str = "pin";

/// Blockstream's pinserver hosts, as listed by its QR unlock page.
const PINSERVER_HOSTS: [&str; 3] = [
    "jadepin.blockstream.com",
    "j8d.io",
    "jadefw.blockstream.com",
];

/// Make the pinserver call a Jade's QR asks for and return the reply frames.
///
/// `request` is the CBOR of the decoded `ur:jade-pin` the Jade shows. The frames
/// are one cycle of a `ur:jade-pin` to loop as an animated QR.
pub async fn qr_pin_reply(
    request: &[u8],
    http: &dyn PinServerHttp,
) -> Result<Vec<String>, JadeError> {
    let message: Value = ciborium::from_reader(request)
        .map_err(|error| protocol(format!("unreadable request: {error}")))?;
    let id = field(&message, "id")
        .and_then(Value::as_text)
        .unwrap_or("0")
        .to_string();
    let http_request = field(&message, "result")
        .and_then(|result| field(result, "http_request"))
        .ok_or_else(|| protocol("not a pinserver request".to_string()))?;
    let on_reply = field(http_request, "on-reply").and_then(Value::as_text);
    if on_reply != Some(EXPECTED_ON_REPLY) {
        return Err(protocol(format!(
            "the Jade asked for '{}', expected '{EXPECTED_ON_REPLY}'",
            on_reply.unwrap_or_default()
        )));
    }
    let params = field(http_request, "params")
        .ok_or_else(|| protocol("no request parameters".to_string()))?;

    let url = field(params, "urls")
        .and_then(Value::as_array)
        .and_then(|urls| {
            urls.iter()
                .filter_map(Value::as_text)
                .find(|url| is_blockstream_pinserver(url))
        })
        .ok_or_else(|| JadeError::PinServerError {
            error_details: "the QR does not name a Blockstream PIN server".to_string(),
        })?;
    // The PIN server takes POST only; a GET would drop the body.
    if field(params, "method")
        .and_then(Value::as_text)
        .is_some_and(|method| method != "POST")
    {
        return Err(protocol(
            "the Jade asked for a method other than POST".to_string(),
        ));
    }
    let data = field(params, "data").ok_or_else(|| protocol("no request data".to_string()))?;
    let body = cbor_to_json(data)?.to_string();

    let response = tokio::time::timeout(HTTP_TIMEOUT, http.request(url, "POST", Some(body)))
        .await
        .map_err(|_| JadeError::PinServerError {
            error_details: "the PIN server did not answer in time".to_string(),
        })??;
    let response: serde_json::Value =
        serde_json::from_slice(&response).map_err(|error| JadeError::PinServerError {
            error_details: format!("the PIN server returned invalid json: {error}"),
        })?;
    if !response.is_object() {
        return Err(JadeError::PinServerError {
            error_details: "the PIN server returned a non-object json body".to_string(),
        });
    }

    let reply = Value::Map(vec![
        (Value::Text("id".into()), Value::Text(id)),
        (
            Value::Text("method".into()),
            Value::Text(EXPECTED_ON_REPLY.into()),
        ),
        (Value::Text("params".into()), json_to_cbor(&response)?),
    ]);
    let mut cbor = Vec::new();
    ciborium::into_writer(&reply, &mut cbor)
        .map_err(|error| protocol(format!("could not encode the reply: {error}")))?;
    encode_registry_item(JADE_PIN, &cbor, MAX_FRAGMENT_LENGTH)
        .map_err(|error| protocol(error.to_string()))
}

fn is_blockstream_pinserver(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| {
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none_or(|port| port == 443)
            && url.host_str().is_some_and(|host| {
                PINSERVER_HOSTS
                    .iter()
                    .any(|known| host.eq_ignore_ascii_case(known))
            })
    })
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value
        .as_map()?
        .iter()
        .find(|(name, _)| name.as_text() == Some(key))
        .map(|(_, value)| value)
}

fn protocol(error_details: String) -> JadeError {
    JadeError::ProtocolError { error_details }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::ur::{UrDecoder, UrPayload};
    use async_trait::async_trait;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakePinServer {
        calls: Mutex<Vec<(String, String, Option<String>)>>,
    }

    #[async_trait]
    impl PinServerHttp for FakePinServer {
        async fn request(
            &self,
            url: &str,
            method: &str,
            body: Option<String>,
        ) -> Result<Vec<u8>, JadeError> {
            self.calls
                .lock()
                .unwrap()
                .push((url.into(), method.into(), body));
            Ok(br#"{"data":"c2VydmVyIHJlcGx5"}"#.to_vec())
        }
    }

    fn text(value: &str) -> Value {
        Value::Text(value.into())
    }

    /// The reply Jade's `auth_user` gives, as its QR carries it.
    fn request(urls: &[&str], on_reply: &str) -> Vec<u8> {
        let message = Value::Map(vec![
            (text("id"), text("qrauth")),
            (
                text("result"),
                Value::Map(vec![(
                    text("http_request"),
                    Value::Map(vec![
                        (
                            text("params"),
                            Value::Map(vec![
                                (
                                    text("urls"),
                                    Value::Array(urls.iter().map(|url| text(url)).collect()),
                                ),
                                (text("method"), text("POST")),
                                (text("accept"), text("json")),
                                (
                                    text("data"),
                                    Value::Map(vec![(text("data"), text("Y2xpZW50"))]),
                                ),
                            ]),
                        ),
                        (text("on-reply"), text(on_reply)),
                    ]),
                )]),
            ),
        ]);
        let mut cbor = Vec::new();
        ciborium::into_writer(&message, &mut cbor).unwrap();
        cbor
    }

    fn decode_frames(frames: &[String]) -> Value {
        let decoder = UrDecoder::new();
        // Loop the cycle the way an animated QR does, so any frame order completes.
        for frame in frames.iter().cycle().take(frames.len() * 3) {
            if let Some(UrPayload::Cbor { ur_type, cbor }) =
                decoder.receive(frame.clone()).unwrap().payload
            {
                assert_eq!(ur_type, JADE_PIN);
                return ciborium::from_reader(cbor.as_slice()).unwrap();
            }
        }
        panic!("frames never completed");
    }

    #[tokio::test]
    async fn posts_to_the_pinserver_and_answers_with_a_pin_message() {
        let server = FakePinServer::default();
        let urls = [
            "http://mrrxtq6tjpbnbm7vh5jt6mpjctn7ggyfy5wegvbeff3x7jrznqawlmid.onion/get_pin",
            "https://j8d.io/get_pin",
        ];
        let frames = qr_pin_reply(&request(&urls, "pin"), &server).await.unwrap();

        let calls = server.calls.lock().unwrap();
        assert_eq!(
            calls.as_slice(),
            [(
                "https://j8d.io/get_pin".to_string(),
                "POST".to_string(),
                Some(r#"{"data":"Y2xpZW50"}"#.to_string())
            )]
        );

        let reply = decode_frames(&frames);
        assert_eq!(field(&reply, "id"), Some(&text("qrauth")));
        assert_eq!(field(&reply, "method"), Some(&text("pin")));
        assert_eq!(
            field(field(&reply, "params").unwrap(), "data"),
            Some(&text("c2VydmVyIHJlcGx5"))
        );
        assert!(frames.iter().all(|frame| frame.starts_with("ur:jade-pin/")));
    }

    #[tokio::test]
    async fn refuses_hosts_other_than_blockstream_pinservers() {
        let server = FakePinServer::default();
        for url in [
            "https://example.com/get_pin",
            "http://j8d.io/get_pin",
            "https://j8d.io:8443/get_pin",
            "https://j8d.io.example.com/get_pin",
        ] {
            let error = qr_pin_reply(&request(&[url], "pin"), &server)
                .await
                .unwrap_err();
            assert!(
                matches!(error, JadeError::PinServerError { .. }),
                "{url}: {error:?}"
            );
        }
        assert!(server.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn refuses_credentials_and_other_http_methods() {
        let server = FakePinServer::default();
        let error = qr_pin_reply(
            &request(&["https://user:pw@j8d.io/get_pin"], "pin"),
            &server,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, JadeError::PinServerError { .. }));

        let mut get = request(&["https://j8d.io/get_pin"], "pin");
        let at = get.windows(4).position(|w| w == b"POST").unwrap();
        get.splice(at..at + 4, *b"GETX");
        let error = qr_pin_reply(&get, &server).await.unwrap_err();
        assert!(matches!(error, JadeError::ProtocolError { .. }));
        assert!(server.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rejects_a_non_object_pin_server_reply() {
        struct ArrayServer;
        #[async_trait]
        impl PinServerHttp for ArrayServer {
            async fn request(
                &self,
                _: &str,
                _: &str,
                _: Option<String>,
            ) -> Result<Vec<u8>, JadeError> {
                Ok(b"[1]".to_vec())
            }
        }
        let error = qr_pin_reply(&request(&["https://j8d.io/get_pin"], "pin"), &ArrayServer)
            .await
            .unwrap_err();
        assert!(matches!(error, JadeError::PinServerError { .. }));
    }

    proptest::proptest! {
        #[test]
        fn never_panics_on_arbitrary_bytes(bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..256)) {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let _ = runtime.block_on(qr_pin_reply(&bytes, &FakePinServer::default()));
        }
    }

    #[tokio::test]
    async fn refuses_any_other_reply_method() {
        let server = FakePinServer::default();
        let error = qr_pin_reply(&request(&["https://j8d.io/get_pin"], "sign_tx"), &server)
            .await
            .unwrap_err();
        assert!(matches!(error, JadeError::ProtocolError { .. }));
        assert!(server.calls.lock().unwrap().is_empty());
    }
}
