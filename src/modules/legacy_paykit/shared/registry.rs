//! Only the generation and noise key are needed to read encrypted state.
//! The 3.2 app settings are discarded during migration.
use serde::Deserialize;

use super::{IdentityMismatch, InvalidBackup, LegacyPaykitBackupError, UnsupportedVersion};

#[derive(Deserialize)]
struct Registry {
    version: u8,
    kind: String,
    key_generation: u64,
    noise_public_key: Option<String>,
}

pub(super) struct Generation {
    pub number: u64,
    pub noise: Option<String>,
}

impl Generation {
    pub fn read(bytes: Option<&[u8]>, minimum: u64) -> Result<Self, LegacyPaykitBackupError> {
        let (number, noise) = if let Some(bytes) = bytes {
            let registry: Registry = serde_json::from_slice(bytes).map_err(|_| InvalidBackup)?;
            if registry.version != 1 || registry.kind != "paykit.app_registry" {
                return Err(UnsupportedVersion);
            }
            (registry.key_generation, registry.noise_public_key)
        } else {
            (1, None)
        };
        if number == 0 || number < minimum {
            return Err(IdentityMismatch);
        }
        Ok(Self { number, noise })
    }
}

#[cfg(test)]
#[test]
fn test_registry_ignores_retired_app_settings() {
    let raw = br#"{
        "version":1, "kind":"paykit.app_registry", "key_generation":3,
        "noise_public_key":"key", "apps":{"old":{"display_name":" "}},
        "default_app_id":"missing", "default_apps_by_endpoint":{"...":"missing"}
    }"#;
    let generation = Generation::read(Some(raw), 2).unwrap();
    assert_eq!(generation.number, 3);
    assert_eq!(generation.noise.as_deref(), Some("key"));
}

#[cfg(test)]
#[test]
fn test_registry_requires_unambiguous_generation() {
    let raw = r#"{"version":1,"kind":"paykit.app_registry","key_generation":3}"#;
    let read = |s: &str| Generation::read(Some(s.as_bytes()), 2);
    assert!(matches!(Generation::read(None, 2), Err(IdentityMismatch)));
    assert!(matches!(
        read(&raw.replace('3', "1")),
        Err(IdentityMismatch)
    ));
    assert!(matches!(
        read(&raw.replace('1', "2")),
        Err(UnsupportedVersion)
    ));
    assert!(matches!(
        read(&raw.replace("app_registry", "other")),
        Err(UnsupportedVersion)
    ));
    for invalid in [
        raw.replace(r#","key_generation":3"#, ""),
        raw.replace('3', r#"3,"key_generation":2"#),
        raw.replace('3', r#"3,"noise_public_key":"a","noise_public_key":"b""#),
    ] {
        assert!(matches!(read(&invalid), Err(InvalidBackup)));
    }
}
