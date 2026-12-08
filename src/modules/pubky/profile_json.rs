//! Pubky app profile documents, ported from Paykit v0.1
//! (`paykit-sdk/src/domain/contacts/{pubky_app,profiles}.rs`).

use serde::Deserialize;
use serde_json::{Map as JsonMap, Value as JsonValue};

use super::errors::PubkyError;
use super::keys::parse_public_key;
use super::{PubkyProfile, PubkyProfileLink};

pub(super) const PUBKY_PROFILE_PATH: &str = "/pub/pubky.app/profile.json";
pub(super) const PUBKY_FOLLOWS_PATH_PREFIX: &str = "/pub/pubky.app/follows/";
pub(super) const SOCIAL_V1_PROFILE_PATH: &str = "/pub/social/v1/profile.json";
pub(super) const SOCIAL_V1_FOLLOWS_PATH_PREFIX: &str = "/pub/social/v1/follows/";
pub(super) const PUBKY_APP_BLOB_PATH_PREFIX: &str = "/pub/pubky.app/blobs/";
pub(super) const PUBKY_APP_FILE_PATH_PREFIX: &str = "/pub/pubky.app/files/";
pub(super) const SOCIAL_V1_FILE_PATH_PREFIX: &str = "/pub/social/v1/files/";
/// The private flag pubky.app writes once it migrated an identity to Pubky social v1.
pub(super) const SOCIAL_V1_MIGRATION_FLAG_PATH: &str = "/priv/social/v1/_migrated.json";
const SOCIAL_V1_MIN_TRANSFORM_REV: u64 = 3;

/// Session capabilities needed to write the Pubky app profile and its avatar.
///
/// They cover the pubky.app (v0) and Pubky social v1 layouts and reading
/// pubky.app's migration flag, which picks between them.
pub const PUBKY_APP_PROFILE_SESSION_CAPABILITIES: &str = "/pub/pubky.app/profile.json:rw,\
/pub/pubky.app/blobs/:rw,/pub/pubky.app/files/:rw,/pub/social/v1/profile.json:rw,\
/pub/social/v1/files/:rw,/priv/social/v1/_migrated.json:r";

/// The layout an identity's profile, follows and avatar use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SocialVersion {
    /// `/pub/pubky.app/`, until pubky.app migrates the identity.
    V0,
    /// `/pub/social/v1/`, once pubky.app migrated it or it has a social v1 profile.
    V1,
}

impl SocialVersion {
    /// The version pubky.app's migration flag records, as pubky.app reads it.
    pub(super) fn from_migration_flag(flag: Option<&[u8]>) -> Self {
        // Only `transform_rev` is read, so serde skips the rest of a large flag
        // without building it in memory.
        #[derive(serde::Deserialize)]
        struct Flag {
            transform_rev: Option<u64>,
        }
        // serde would also take `[3]` for the struct, so only an object counts.
        let transform_rev = flag
            .filter(|bytes| bytes.trim_ascii_start().starts_with(b"{"))
            .and_then(|bytes| serde_json::from_slice::<Flag>(bytes).ok())
            .and_then(|flag| flag.transform_rev);
        if transform_rev.is_some_and(|rev| rev >= SOCIAL_V1_MIN_TRANSFORM_REV) {
            Self::V1
        } else {
            Self::V0
        }
    }

    pub(super) fn profile_path(self) -> &'static str {
        match self {
            Self::V0 => PUBKY_PROFILE_PATH,
            Self::V1 => SOCIAL_V1_PROFILE_PATH,
        }
    }

    /// Largest profile document the layout's readers accept: pubky.app's social
    /// v1 reader takes 64 KiB, and Bitkit reads pubky.app (v0) up to 256 KiB.
    pub(super) fn max_profile_bytes(self) -> usize {
        match self {
            Self::V0 => 256 * 1024,
            Self::V1 => 64 * 1024,
        }
    }

    pub(super) fn follows_path_prefix(self) -> &'static str {
        match self {
            Self::V0 => PUBKY_FOLLOWS_PATH_PREFIX,
            Self::V1 => SOCIAL_V1_FOLLOWS_PATH_PREFIX,
        }
    }
}

/// Changes to the identity's Pubky app profile.
///
/// `None` keeps the stored value. An empty `bio` or `image`, or empty `links`,
/// removes that field. `status` and keys other apps added are always kept.
#[derive(uniffi::Record, Clone, Debug, Default)]
pub struct PubkyProfileUpdate {
    /// New display name.
    pub name: Option<String>,
    /// New bio.
    pub bio: Option<String>,
    /// New image URI, normally one returned by `upload_pubky_app_avatar`.
    pub image: Option<String>,
    /// New links, replacing the stored list.
    pub links: Option<Vec<PubkyProfileLink>>,
}

// Write rules (pubky-app-specs user rules).
const NAME_MIN_CHARS: usize = 3;
const NAME_MAX_CHARS: usize = 50;
const DELETED_NAME: &str = "[DELETED]";
const BIO_MAX_CHARS: usize = 160;
const IMAGE_MAX_CHARS: usize = 300;
const LINKS_MAX_COUNT: usize = 5;
const LINK_TITLE_MAX_CHARS: usize = 100;
const LINK_URL_MAX_CHARS: usize = 300;
const AVATAR_FILE_NAME: &str = "avatar";

// Read bounds: looser, so other apps' profiles still show.
const READ_NAME_MAX_CHARS: usize = 128;
const READ_TEXT_MAX_CHARS: usize = 4096;
const READ_URI_MAX_CHARS: usize = 2048;
const READ_LINKS_MAX: usize = 32;

#[derive(Deserialize)]
struct StoredProfile {
    name: String,
    #[serde(default)]
    bio: Option<String>,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    links: Option<Vec<StoredLink>>,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Deserialize)]
struct StoredLink {
    title: String,
    url: String,
}

impl From<StoredProfile> for PubkyProfile {
    fn from(stored: StoredProfile) -> Self {
        PubkyProfile {
            name: stored.name,
            bio: stored.bio,
            image: stored.image,
            links: stored.links.map(|links| {
                links
                    .into_iter()
                    .map(|link| PubkyProfileLink {
                        title: link.title,
                        url: link.url,
                    })
                    .collect()
            }),
            status: stored.status,
        }
    }
}

/// Parse a stored profile, dropping optional fields that break the read bounds.
pub(super) fn parse_pubky_profile_json(raw: &[u8]) -> Result<PubkyProfile, PubkyError> {
    let stored = serde_json::from_slice::<StoredProfile>(raw).map_err(|e| {
        PubkyError::ProfileParseFailed {
            reason: e.to_string(),
        }
    })?;
    let mut profile = PubkyProfile::from(stored);
    let ok = |value: &Option<String>, max, allow_empty| {
        read_text(value.as_deref(), max, allow_empty).is_ok()
    };
    if !ok(&profile.bio, READ_TEXT_MAX_CHARS, true) {
        profile.bio = None;
    }
    if !ok(&profile.image, READ_URI_MAX_CHARS, false) {
        profile.image = None;
    }
    if !ok(&profile.status, READ_TEXT_MAX_CHARS, true) {
        profile.status = None;
    }
    if let Some(links) = profile.links.take() {
        let valid: Vec<_> = links
            .into_iter()
            .take(READ_LINKS_MAX)
            .filter(|link| {
                read_text(Some(&link.title), READ_NAME_MAX_CHARS, true).is_ok()
                    && read_text(Some(&link.url), READ_URI_MAX_CHARS, false).is_ok()
            })
            .collect();
        profile.links = (!valid.is_empty()).then_some(valid);
    }
    read_text(Some(&profile.name), READ_NAME_MAX_CHARS, false).map_err(|reason| {
        PubkyError::ProfileParseFailed {
            reason: format!("profile name {reason}"),
        }
    })?;
    Ok(profile)
}

fn read_text(value: Option<&str>, max: usize, allow_empty: bool) -> Result<(), String> {
    let Some(value) = value else {
        return Ok(());
    };
    if !allow_empty && value.trim().is_empty() {
        return Err("must not be empty".into());
    }
    if value.chars().count() > max {
        return Err(format!("must not exceed {max} characters"));
    }
    if value.chars().any(char::is_control) {
        return Err("must not contain control characters".into());
    }
    Ok(())
}

/// Apply `update` to the stored profile JSON and return the bytes to write.
///
/// `current` is the stored document, or `None` for a first profile, which
/// needs a name.
pub(super) fn merge_pubky_profile_json(
    current: Option<&[u8]>,
    update: &PubkyProfileUpdate,
    version: SocialVersion,
) -> Result<Vec<u8>, PubkyError> {
    let mut document = match current {
        Some(bytes) => {
            serde_json::from_slice::<JsonMap<String, JsonValue>>(bytes).map_err(|e| {
                PubkyError::invalid(format!("stored Pubky profile is not a JSON object: {e}"))
            })?
        }
        None => JsonMap::new(),
    };
    if let Some(name) = &update.name {
        document.insert("name".into(), JsonValue::String(name.trim().to_owned()));
    }
    set_or_remove(&mut document, "bio", update.bio.as_deref());
    set_or_remove(&mut document, "image", update.image.as_deref());
    if let Some(links) = &update.links {
        if links.is_empty() {
            document.remove("links");
        } else {
            let links = links
                .iter()
                .map(|link| serde_json::json!({ "title": link.title.trim(), "url": link.url.trim() }))
                .collect();
            document.insert("links".into(), JsonValue::Array(links));
        }
    }

    let profile: PubkyProfile =
        serde_json::from_value::<StoredProfile>(JsonValue::Object(document.clone()))
            .map_err(|e| PubkyError::invalid(format!("invalid Pubky profile: {e}")))?
            .into();
    validate_update(&profile, update, current.is_none())?;
    if version == SocialVersion::V1 {
        validate_social_v1_update(&profile, update)?;
    }
    serde_json::to_vec(&document)
        .map_err(|e| PubkyError::invalid(format!("encode Pubky profile: {e}")))
}

fn set_or_remove(document: &mut JsonMap<String, JsonValue>, key: &str, value: Option<&str>) {
    match value.map(str::trim) {
        Some("") => {
            document.remove(key);
        }
        Some(value) => {
            document.insert(key.into(), JsonValue::String(value.to_owned()));
        }
        None => {}
    }
}

/// Validate only what `update` writes, plus the name of a profile it creates,
/// so a stored field this app does not edit never blocks a save.
fn validate_update(
    profile: &PubkyProfile,
    update: &PubkyProfileUpdate,
    creating: bool,
) -> Result<(), PubkyError> {
    if creating || update.name.is_some() {
        validate_name(&profile.name)?;
    }
    if update.bio.is_some() {
        if let Some(bio) = &profile.bio {
            max_chars(bio, BIO_MAX_CHARS, "bio")?;
        }
    }
    if update.image.is_some() {
        if let Some(image) = &profile.image {
            uri(image, IMAGE_MAX_CHARS, "image")?;
        }
    }
    if update.links.is_some() {
        if let Some(links) = &profile.links {
            if links.len() > LINKS_MAX_COUNT {
                return Err(PubkyError::invalid(format!(
                    "Pubky profile must not have more than {LINKS_MAX_COUNT} links"
                )));
            }
            for link in links {
                if link.title.trim().is_empty() {
                    return Err(PubkyError::invalid(
                        "Pubky profile link title must not be empty",
                    ));
                }
                max_chars(&link.title, LINK_TITLE_MAX_CHARS, "link title")?;
                uri(&link.url, LINK_URL_MAX_CHARS, "link URL")?;
            }
        }
    }
    Ok(())
}

/// Pubky social v1 stores an image as a canonical `pubky://`, `http://` or
/// `https://` reference and a link as a web URL, and a public profile never
/// references a private object.
fn validate_social_v1_update(
    profile: &PubkyProfile,
    update: &PubkyProfileUpdate,
) -> Result<(), PubkyError> {
    if update.image.is_some() {
        if let Some(image) = &profile.image {
            if image.starts_with("pubky") {
                social_v1_pubky_reference(image)?;
            } else if !is_web_uri(image) {
                return Err(PubkyError::invalid(
                    "Pubky profile image must be a canonical pubky or web URI",
                ));
            }
        }
    }
    if update.links.is_some() {
        for link in profile.links.iter().flatten() {
            if !is_web_uri(&link.url) {
                return Err(PubkyError::invalid(
                    "Pubky profile link URL must be a canonical http or https URL",
                ));
            }
        }
    }
    Ok(())
}

fn social_v1_pubky_reference(uri: &str) -> Result<(), PubkyError> {
    let invalid =
        || PubkyError::invalid("Pubky profile image must be a canonical pubky or web URI");
    let rest = uri.strip_prefix("pubky://").ok_or_else(invalid)?;
    let (host, path) = match rest.split_once('/') {
        Some((host, path)) => (host, Some(path)),
        None => (rest, None),
    };
    // The host is the key itself, already in canonical z-base32.
    if host.contains(['@', ':']) || parse_public_key(host).map_err(|_| invalid())?.z32() != host {
        return Err(invalid());
    }
    let Some(path) = path else {
        return Ok(());
    };
    let canonical = |seg: &str| {
        !seg.is_empty()
            && seg != "."
            && seg != ".."
            && !seg
                .chars()
                .any(|c| matches!(c, '%' | '?' | '#') || c.is_ascii_control() || c.is_whitespace())
    };
    if !path.split('/').all(canonical) {
        return Err(invalid());
    }
    if path == "priv" || path.starts_with("priv/") {
        return Err(PubkyError::invalid(
            "Pubky profile image must not reference a private object",
        ));
    }
    Ok(())
}

fn is_web_uri(uri: &str) -> bool {
    let Some(rest) = uri
        .strip_prefix("http://")
        .or_else(|| uri.strip_prefix("https://"))
    else {
        return false;
    };
    if uri
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return false;
    }
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = if host_port.starts_with('[') {
        host_port
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    !host.is_empty()
}

fn validate_name(name: &str) -> Result<(), PubkyError> {
    let chars = name.chars().count();
    if !(NAME_MIN_CHARS..=NAME_MAX_CHARS).contains(&chars)
        || name == DELETED_NAME
        || name.chars().any(char::is_control)
    {
        return Err(PubkyError::invalid(format!(
            "Pubky profile name must be {NAME_MIN_CHARS} to {NAME_MAX_CHARS} characters"
        )));
    }
    Ok(())
}

fn max_chars(value: &str, max: usize, field: &str) -> Result<(), PubkyError> {
    if value.chars().any(char::is_control) {
        return Err(PubkyError::invalid(format!(
            "Pubky profile {field} must not contain control characters"
        )));
    }
    if value.chars().count() > max {
        return Err(PubkyError::invalid(format!(
            "Pubky profile {field} must not exceed {max} characters"
        )));
    }
    Ok(())
}

fn uri(value: &str, max: usize, field: &str) -> Result<(), PubkyError> {
    if value.trim().is_empty() {
        return Err(PubkyError::invalid(format!(
            "Pubky profile {field} must not be empty"
        )));
    }
    max_chars(value, max, field)?;
    url::Url::parse(value)
        .map(|_| ())
        .map_err(|_| PubkyError::invalid(format!("Pubky profile {field} must be a valid URI")))
}

/// Content revision of stored bytes: what callers pass back to write safely.
pub(super) fn content_revision(bytes: &[u8]) -> String {
    format!("blake3:{}", blake3::hash(bytes).to_hex())
}

/// Blob id: Crockford Base32 of the first half of the content's BLAKE3 hash.
pub(super) fn pubky_app_blob_id(bytes: &[u8]) -> String {
    base32::encode(
        base32::Alphabet::Crockford,
        &blake3::hash(bytes).as_bytes()[..16],
    )
}

/// Pubky social v1 file name: the blob id and the extension of `content_type`.
pub(super) fn social_v1_file_name(bytes: &[u8], content_type: &str) -> String {
    let extension = match content_type {
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "jpg",
    };
    format!("{}.{extension}", pubky_app_blob_id(bytes))
}

/// File id: Crockford Base32 of the big-endian creation time in microseconds.
pub(super) fn pubky_app_timestamp_id(timestamp_micros: i64) -> String {
    base32::encode(base32::Alphabet::Crockford, &timestamp_micros.to_be_bytes())
}

/// File record pointing at an uploaded avatar blob.
pub(super) fn pubky_app_avatar_file_json(
    blob_uri: &str,
    content_type: &str,
    size: usize,
    created_at_micros: i64,
) -> Result<Vec<u8>, PubkyError> {
    serde_json::to_vec(&serde_json::json!({
        "name": AVATAR_FILE_NAME,
        "created_at": created_at_micros,
        "src": blob_uri,
        "content_type": content_type,
        "size": size,
    }))
    .map_err(|e| PubkyError::invalid(format!("encode Pubky app file record: {e}")))
}

/// Followed keys from follow entries of either layout, sorted and deduplicated.
pub(super) fn follow_keys(entries: Vec<pubky::PubkyResource>) -> Vec<String> {
    let mut keys: Vec<String> = entries
        .into_iter()
        .filter_map(|entry| {
            let path = entry.path.as_str();
            let value = match path.strip_prefix(SOCIAL_V1_FOLLOWS_PATH_PREFIX) {
                Some(value) => value.strip_suffix(".json")?,
                None => path.strip_prefix(PUBKY_FOLLOWS_PATH_PREFIX)?,
            };
            if value.is_empty() || value.contains('/') {
                return None;
            }
            parse_public_key(value).ok().map(|key| key.z32())
        })
        .collect();
    keys.sort();
    keys.dedup();
    keys
}
