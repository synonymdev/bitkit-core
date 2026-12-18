//! Only authenticated state can supply records. The public 3.2 registry
//! identifies the generation but must not lower a locally remembered floor.
use serde::{
    de::{Error, MapAccess, Visitor},
    Deserialize, Deserializer,
};
use std::{collections::HashMap, fmt, marker::PhantomData};

use super::{IdentityMismatch, InvalidBackup, LegacyPaykitBackupError, UnsupportedVersion};
use crate::modules::legacy_paykit::receipts::{valid_app_id, valid_endpoint};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    version: u8,
    kind: String,
    key_generation: u64,
    noise_public_key: Option<String>,
    #[serde(deserialize_with = "unique")]
    apps: HashMap<String, App>,
    default_app_id: Option<String>,
    #[serde(deserialize_with = "unique")]
    default_apps_by_endpoint: HashMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct App {
    display_name: String,
    capabilities: Capabilities,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Capabilities {
    private_payments: bool,
    payment_requests: bool,
    receipts: bool,
    #[serde(rename = "outgoing_payments")]
    _outgoing: bool,
}

fn unique<'de, D, V>(de: D) -> Result<HashMap<String, V>, D::Error>
where
    D: Deserializer<'de>,
    V: Deserialize<'de>,
{
    struct Unique<V>(PhantomData<V>);
    impl<'de, V: Deserialize<'de>> Visitor<'de> for Unique<V> {
        type Value = HashMap<String, V>;
        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("unique keys")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Self::Value, A::Error> {
            let mut map = HashMap::new();
            while let Some((key, value)) = entries.next_entry()? {
                if map.insert(key, value).is_some() {
                    return Err(A::Error::custom("duplicate registry key"));
                }
            }
            Ok(map)
        }
    }
    de.deserialize_map(Unique(PhantomData))
}

pub(super) struct Generation {
    pub number: u64,
    pub noise: Option<String>,
}

impl Generation {
    pub fn read(bytes: Option<&[u8]>, minimum: u64) -> Result<Self, LegacyPaykitBackupError> {
        let generation = if let Some(bytes) = bytes {
            let r: Registry = serde_json::from_slice(bytes).map_err(|_| InvalidBackup)?;
            if r.version != 1 || r.kind != "paykit.app_registry" {
                return Err(UnsupportedVersion);
            }
            if r.apps.len() > 64
                || r.default_apps_by_endpoint.len() > 256
                || r.default_app_id.is_some_and(|id| !r.apps.contains_key(&id))
                || r.default_apps_by_endpoint
                    .iter()
                    .any(|(name, id)| !valid_endpoint(name) || !r.apps.contains_key(id))
                || r.apps.iter().any(|(id, app)| {
                    let caps = &app.capabilities;
                    !valid_app_id(id)
                        || app.display_name.trim().is_empty()
                        || app.display_name.len() > 128
                        || app.display_name.chars().any(char::is_control)
                        || r.noise_public_key.is_none()
                            && (caps.private_payments || caps.payment_requests || caps.receipts)
                })
            {
                return Err(InvalidBackup);
            }
            Self {
                number: r.key_generation,
                noise: r.noise_public_key,
            }
        } else {
            Self {
                number: 1,
                noise: None,
            }
        };
        if generation.number == 0 || generation.number < minimum {
            return Err(IdentityMismatch);
        }
        Ok(generation)
    }
}

#[cfg(test)]
#[test]
fn test_shared_state_registry_shape_and_generation() {
    let raw = r#"{"version":1,"kind":"paykit.app_registry","key_generation":3,"apps":{},"default_apps_by_endpoint":{}}"#;
    let read = |s: &str| Generation::read(Some(s.as_bytes()), 2);
    assert_eq!(read(raw).unwrap().number, 3);
    assert!(matches!(Generation::read(None, 2), Err(IdentityMismatch)));
    assert!(matches!(
        Generation::read(Some(raw.as_bytes()), 4),
        Err(IdentityMismatch)
    ));
    for modified in [
        raw.replace("\"apps\":{},", ""),
        raw.replace("\"apps\":", "\"unknown\":1,\"apps\":"),
        raw.replace("\"apps\":", "\"apps\":{},\"apps\":"),
        raw.replace("\"apps\":", "\"default_app_id\":\"missing\",\"apps\":"),
    ] {
        assert!(matches!(read(&modified), Err(InvalidBackup)));
    }
    assert!(serde_json::from_str::<Registry>(&raw.replace(
        "\"default_apps_by_endpoint\":{}",
        "\"default_apps_by_endpoint\":{\"a\":\"one\",\"a\":\"two\"}"
    ))
    .is_err());
}

#[cfg(test)]
#[test]
fn test_shared_state_registry_checks_apps_and_endpoint_defaults() {
    use serde_json::json;
    let app = json!({
        "display_name": "Wallet",
        "capabilities": {
            "private_payments": false, "payment_requests": false,
            "receipts": false, "outgoing_payments": true
        }
    });
    let valid = json!({
        "version": 1, "kind": "paykit.app_registry", "key_generation": 1,
        "apps": {"wallet": app}, "default_app_id": "wallet",
        "default_apps_by_endpoint": {"btc-lightning-bolt11": "wallet"}
    });
    let read = |data: &serde_json::Value| Generation::read(Some(data.to_string().as_bytes()), 1);
    assert!(read(&valid).is_ok());
    for (path, value) in [
        ("/apps/wallet/display_name", json!(" ")),
        ("/apps/wallet/display_name", json!("é".repeat(65))),
        ("/apps/wallet/display_name", json!("wallet\nname")),
        ("/apps/wallet/capabilities/private_payments", json!(true)),
        ("/apps/wallet/capabilities/payment_requests", json!(true)),
        ("/apps/wallet/capabilities/receipts", json!(true)),
        ("/default_apps_by_endpoint", json!({"...": "wallet"})),
        ("/default_apps_by_endpoint", json!({"btc": "unknown"})),
    ] {
        let mut invalid = valid.clone();
        *invalid.pointer_mut(path).unwrap() = value;
        assert!(matches!(read(&invalid), Err(InvalidBackup)), "{path}");
    }
    let mut many = valid;
    for n in 1..64 {
        many["apps"][format!("app-{n}")] = app.clone();
    }
    for n in 1..256 {
        many["default_apps_by_endpoint"][format!("asset-{n}")] = json!("wallet");
    }
    assert!(read(&many).is_ok());
    many["default_apps_by_endpoint"]["extra"] = json!("wallet");
    assert!(matches!(read(&many), Err(InvalidBackup)));
    many["default_apps_by_endpoint"] = json!({});
    many["apps"]["extra"] = app;
    assert!(matches!(read(&many), Err(InvalidBackup)));
}
