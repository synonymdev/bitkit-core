use pubky_app_specs::{PubkyAppUser, PubkyAppUserLink};

use super::client::get_pubky;
use super::errors::PubkyError;

const PROFILE_PATH: &str = "/pub/pubky.app/profile.json";
const FOLLOWS_PATH: &str = "/pub/pubky.app/follows/";
/// Entries [`fetch_pubky_contacts`] asks for at once, the most a homeserver gives in one page.
const CONTACTS_PAGE_LIMIT: u16 = 1_000;
/// The most follows [`fetch_pubky_contacts`] reads.
const MAX_CONTACTS: usize = 10_000;

#[derive(uniffi::Record, Debug, Clone)]
pub struct PubkyProfileLink {
    pub title: String,
    pub url: String,
}

#[derive(uniffi::Record, Debug, Clone)]
pub struct PubkyProfile {
    pub name: String,
    pub bio: Option<String>,
    pub image: Option<String>,
    pub links: Option<Vec<PubkyProfileLink>>,
    pub status: Option<String>,
}

impl From<PubkyAppUserLink> for PubkyProfileLink {
    fn from(link: PubkyAppUserLink) -> Self {
        PubkyProfileLink {
            title: link.title,
            url: link.url,
        }
    }
}

impl From<PubkyAppUser> for PubkyProfile {
    fn from(user: PubkyAppUser) -> Self {
        PubkyProfile {
            name: user.name,
            bio: user.bio,
            image: user.image,
            links: user
                .links
                .map(|links| links.into_iter().map(PubkyProfileLink::from).collect()),
            status: user.status,
        }
    }
}

fn is_not_found(err: &impl std::fmt::Display) -> bool {
    let msg = err.to_string();
    msg.contains("404") || msg.to_lowercase().contains("not found")
}

/// Read the public file at `path` (`/pub/…`) of `owner` (raw z32 or
/// `pubky`-prefixed), or `None` when it is not published. A body over
/// `max_bytes` fails with [`PubkyError::InvalidInput`] and is not read further.
pub(crate) async fn fetch_public_file_if_any(
    owner: &str,
    path: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, PubkyError> {
    let addr = public_resource(owner, path)?;
    let pubky = get_pubky()?;
    match pubky.public_storage().get(&addr).await {
        Ok(response) => read_response(response, max_bytes, "fetch public Pubky file").await,
        Err(e) if is_not_found(&e) => Ok(None),
        Err(e) => Err(PubkyError::FetchFailed {
            reason: e.to_string(),
        }),
    }
}

/// Fetch and parse a user's `profile.json` by their public key (z32-encoded).
pub async fn fetch_pubky_profile(public_key: String) -> Result<PubkyProfile, PubkyError> {
    let addr = public_resource(&public_key, PROFILE_PATH).map_err(|e| PubkyError::FetchFailed {
        reason: e.to_string(),
    })?;
    let pubky = get_pubky()?;

    let response = pubky.public_storage().get(&addr).await.map_err(|e| {
        if is_not_found(&e) {
            PubkyError::ProfileNotFound
        } else {
            PubkyError::FetchFailed {
                reason: e.to_string(),
            }
        }
    })?;

    let bytes = read_found(response, MAX_PUBKY_PROFILE_BYTES, "fetch Pubky profile").await?;

    let user: PubkyAppUser =
        serde_json::from_slice(&bytes).map_err(|e| PubkyError::ProfileParseFailed {
            reason: e.to_string(),
        })?;

    Ok(PubkyProfile::from(user))
}

/// Fetch the followed public keys for a user, from every page of the listing. Returns an empty
/// list if the user has no follows. More than 10,000 of them, or a listing of more than 100 pages,
/// fail with [`PubkyError::FetchFailed`], so a list is never cut short.
pub async fn fetch_pubky_contacts(public_key: String) -> Result<Vec<String>, PubkyError> {
    let addr = public_resource(&public_key, FOLLOWS_PATH).map_err(|e| PubkyError::FetchFailed {
        reason: e.to_string(),
    })?;
    let directory: pubky::PubkyResource =
        addr.parse()
            .map_err(|e: pubky::Error| PubkyError::FetchFailed {
                reason: e.to_string(),
            })?;
    let entries = list_all(
        &directory,
        CONTACTS_PAGE_LIMIT,
        MAX_CONTACTS,
        "fetch Pubky contacts",
    )
    .await
    .map_err(|e| PubkyError::FetchFailed {
        reason: e.to_string(),
    })?;

    let mut contacts = Vec::new();
    for entry in entries {
        let url_str = entry.to_pubky_url();
        if url_str.ends_with('/') {
            continue;
        }
        if let Some(pk_str) = url_str.rsplit('/').next().filter(|s| !s.is_empty()) {
            contacts.push(pk_str.to_string());
        }
    }

    Ok(contacts)
}

// ---------------------------------------------------------------------------
// Profile with revision, writes and follows, ported from Paykit v0.1
// (`paykit-sdk/src/runtime/{pubky_app_profile,profiles}.rs`).
// ---------------------------------------------------------------------------

use pubky::{PubkySession, PublicKey, StorageLock};

use super::client::{new_accounts, with_session};
use super::errors::{describe, is_not_found as is_missing};
use super::grant::{covers, parse_capabilities, session_capabilities};
use super::keys::parse_public_key;
use super::lock::{lock_error, missing_scope, with_write_lock, with_write_lock_to_retake};
use super::profile_json::*;
use super::resolve::{decode_pubky_uri, list_page, read_found, read_response};

const MAX_PUBKY_PROFILE_BYTES: usize = 256 * 1024;
// The flag lists every migrated object path; pubky.app reads it up to 64 MiB.
const MAX_MIGRATION_FLAG_BYTES: usize = 64 * 1024 * 1024;
const MAX_PUBKY_APP_AVATAR_BYTES: usize = 5 * 1024 * 1024;
const PUBKY_APP_PATH_PREFIX: &str = "/pub/pubky.app/";
const SOCIAL_V1_MIGRATION_FLAG_CAPABILITY: &str = "/priv/social/v1/_migrated.json:r";
const LIST_PAGE_LIMIT: u16 = 100;
const LIST_MAX_PAGES: usize = 100;

/// A Pubky app profile with the revision of the exact bytes it was read from.
#[derive(uniffi::Record, Debug, Clone)]
pub struct PubkyProfileSnapshot {
    /// Profile owner, raw z32.
    pub public_key: String,
    /// The profile.
    pub profile: PubkyProfile,
    /// Content revision to pass back when publishing or deleting.
    pub revision: String,
    /// Read or publish time, RFC 3339.
    pub fetched_at: String,
}

/// Session capabilities the Pubky app profile calls need.
pub fn pubky_app_profile_session_capabilities() -> String {
    PUBKY_APP_PROFILE_SESSION_CAPABILITIES.to_string()
}

/// Fetch a Pubky app profile with its revision, or `None` when there is none.
///
/// Pass `session_secret` when `public_key` is the signed-in identity: its
/// profile is then read from the layout pubky.app's migration flag picks.
/// Otherwise the profile is read from Pubky social v1 when it has one there,
/// else from pubky.app (v0).
pub async fn fetch_pubky_profile_with_revision(
    public_key: String,
    session_secret: Option<String>,
) -> Result<Option<PubkyProfileSnapshot>, PubkyError> {
    let owner = parse_public_key(&public_key)?;
    let version = readable_own_social_version(&owner, session_secret.as_deref()).await?;
    let found = match version {
        Some(version) => fetch_public_with_revision(&owner, version.profile_path()).await?,
        None => match fetch_public_with_revision(&owner, SOCIAL_V1_PROFILE_PATH).await? {
            Some(found) => Some(found),
            None => fetch_public_with_revision(&owner, PUBKY_PROFILE_PATH).await?,
        },
    };
    let Some((raw, revision)) = found else {
        return Ok(None);
    };
    Ok(Some(PubkyProfileSnapshot {
        public_key: owner.z32(),
        profile: parse_pubky_profile_json(&raw)?,
        revision,
        fetched_at: now_rfc3339(),
    }))
}

/// Apply `update` to the signed-in identity's Pubky app profile.
///
/// Only the fields `update` names change. Pass `None` to create the first
/// profile, or the revision from [`fetch_pubky_profile_with_revision`]; the
/// write runs under the homeserver locks of both profile paths and fails with
/// [`PubkyError::ConcurrentUpdate`] when the stored profile no longer matches.
/// It goes to Pubky social v1 once pubky.app migrated the identity or it has a
/// social v1 profile, else to pubky.app (v0); a first profile for an identity
/// with nothing under `/pub/pubky.app/` goes to social v1. The session must
/// hold [`pubky_app_profile_session_capabilities`].
///
/// The first publish of an identity whose account [`pubky_grant_sign_up`] just
/// created in this process, without an expected revision, takes fewer steps:
/// under the social v1 lock it reads the social v1 profile and lists pubky.app
/// (v0). It fails with [`PubkyError::ConcurrentUpdate`] when a profile is there.
/// Otherwise it writes to social v1 with nothing under pubky.app, and goes on as
/// every other publish does with something there.
///
/// [`pubky_grant_sign_up`]: super::pubky_grant_sign_up
pub async fn publish_pubky_profile(
    session_secret: String,
    update: PubkyProfileUpdate,
    expected_revision: Option<String>,
) -> Result<PubkyProfileSnapshot, PubkyError> {
    with_session(&session_secret, |session| {
        publish_profile_with(session, &update, expected_revision.as_deref())
    })
    .await
}

async fn publish_profile_with(
    session: PubkySession,
    update: &PubkyProfileUpdate,
    expected_revision: Option<&str>,
) -> Result<PubkyProfileSnapshot, PubkyError> {
    let owner = session.info().public_key().clone();
    // Taken by every publish, so only the first one after the sign-up can use it.
    if new_accounts()?.take(&owner) && expected_revision.is_none() {
        if let Some(published) = publish_first_profile(&session, update).await? {
            return Ok(published);
        }
    }
    let layout = own_social_version(&session).await?;
    let version = match layout {
        SocialVersion::V0
            if expected_revision.is_none() && !has_pubky_app_data(&session).await? =>
        {
            SocialVersion::V1
        }
        version => version,
    };
    let path = version.profile_path();
    let current = match fetch_public_with_revision(&owner, path).await? {
        Some((raw, revision)) if Some(revision.as_str()) == expected_revision => Some(raw),
        None if expected_revision.is_none() => None,
        _ => return Err(profile_changed()),
    };
    let (bytes, revision, profile) = merged_profile(current.as_deref(), update, version)?;
    // Both profile paths stay locked, pubky.app (v0) first as delete takes
    // them, so neither the layout nor the stored revision moves under the
    // write. The revision is re-checked, so the merge used exactly the stored
    // bytes.
    //
    // Limit: the locks hold off writers that check them, not an unlocked
    // upload the homeserver accepted before the lock was taken. pubky-homeserver
    // 0.16.2 lets such an upload land after the re-check, and takes no ETag
    // condition on a write, so this client cannot see it; the next edit's
    // revision check does.
    let expected = expected_revision;
    let session_ref = &session;
    with_write_lock(&session, PUBKY_PROFILE_PATH, |v0_lock| async move {
        let v0_lock = &v0_lock;
        with_write_lock(session_ref, SOCIAL_V1_PROFILE_PATH, |v1_lock| async move {
            // pubky.app may have migrated the identity since the layout was read.
            if own_social_version(session_ref).await? != layout {
                return Err(profile_changed());
            }
            // A first profile went to social v1 because pubky.app had no data.
            if version != layout && has_pubky_app_data(session_ref).await? {
                return Err(profile_changed());
            }
            let stored = read_own(session_ref, path, MAX_PUBKY_PROFILE_BYTES).await?;
            if stored.as_deref().map(content_revision).as_deref() != expected {
                return Err(profile_changed());
            }
            let lock = match version {
                SocialVersion::V1 => &v1_lock,
                SocialVersion::V0 => v0_lock,
            };
            write_locked_profile(session_ref, lock, bytes).await
        })
        .await
    })
    .await?;
    Ok(published_snapshot(&owner, profile, revision))
}

/// Write the first profile of an account that a sign-up just created, or
/// return `None` when the account holds pubky.app (v0) data and no social v1
/// profile, for the full way to decide.
///
/// Nothing can have been there before the account was, so the layout is social
/// v1 without asking. That the sign-up created it is only a hint, though:
/// something can have been written since. So the social v1 profile is read and
/// the pubky.app folder listed under the social v1 lock. A pubky.app profile
/// written between that look and the write is still hidden behind this one.
async fn publish_first_profile(
    session: &PubkySession,
    update: &PubkyProfileUpdate,
) -> Result<Option<PubkyProfileSnapshot>, PubkyError> {
    require_profile_scope(session)?;
    let written = with_write_lock_to_retake(session, SOCIAL_V1_PROFILE_PATH, |lock| async move {
        let (social, has_pubky_app_data) = tokio::join!(
            read_own(session, SOCIAL_V1_PROFILE_PATH, MAX_PUBKY_PROFILE_BYTES),
            has_pubky_app_data(session),
        );
        let (social, has_pubky_app_data) = (social?, has_pubky_app_data?);
        // Before the full way, which a delete of that profile could let through.
        if social.is_some() {
            return Err(profile_changed());
        }
        if has_pubky_app_data {
            return Ok(None);
        }
        let (bytes, revision, profile) = merged_profile(None, update, SocialVersion::V1)?;
        write_locked_profile(session, &lock, bytes).await?;
        Ok(Some((profile, revision)))
    })
    .await?;
    Ok(written.map(|(profile, revision)| {
        published_snapshot(session.info().public_key(), profile, revision)
    }))
}

/// The bytes `update` makes of `current`, their revision and what they read as.
fn merged_profile(
    current: Option<&[u8]>,
    update: &PubkyProfileUpdate,
    version: SocialVersion,
) -> Result<(Vec<u8>, String, PubkyProfile), PubkyError> {
    let bytes = merge_pubky_profile_json(current, update, version)?;
    if bytes.len() > version.max_profile_bytes() {
        return Err(PubkyError::invalid(format!(
            "Pubky profile would be {} bytes, over the {} its layout reads",
            bytes.len(),
            version.max_profile_bytes()
        )));
    }
    let revision = content_revision(&bytes);
    let profile = parse_pubky_profile_json(&bytes)?;
    Ok((bytes, revision, profile))
}

async fn write_locked_profile(
    session: &PubkySession,
    lock: &StorageLock,
    bytes: Vec<u8>,
) -> Result<(), PubkyError> {
    session
        .storage()
        .put_locked(lock, bytes)
        .await
        .map_err(|e| lock_error("write Pubky profile", e))?;
    Ok(())
}

fn published_snapshot(
    owner: &PublicKey,
    profile: PubkyProfile,
    revision: String,
) -> PubkyProfileSnapshot {
    PubkyProfileSnapshot {
        public_key: owner.z32(),
        profile,
        revision,
        fetched_at: now_rfc3339(),
    }
}

/// Delete the signed-in identity's Pubky app profile at the revision it was read at.
///
/// The delete holds the locks of both profile paths, pubky.app (v0) first. An
/// absent profile is already deleted. As for a publish, an unlocked upload the
/// homeserver accepted before the locks can still land after the revision
/// check. A changed profile fails with
/// [`PubkyError::ConcurrentUpdate`] before anything is deleted. A social v1
/// identity's pubky.app copy is deleted first. The avatar stays, since other
/// files may share its content.
pub async fn delete_pubky_profile(
    session_secret: String,
    expected_revision: String,
) -> Result<(), PubkyError> {
    with_session(&session_secret, |session| {
        delete_profile_with(session, &expected_revision)
    })
    .await
}

async fn delete_profile_with(
    session: PubkySession,
    expected_revision: &str,
) -> Result<(), PubkyError> {
    new_accounts()?.take(session.info().public_key());
    let version = own_social_version(&session).await?;
    let session = &session;
    with_write_lock(session, PUBKY_PROFILE_PATH, |v0_lock| async move {
        let v0_lock = &v0_lock;
        with_write_lock(session, SOCIAL_V1_PROFILE_PATH, |v1_lock| async move {
            // pubky.app may have migrated the identity since the layout was read.
            if own_social_version(session).await? != version {
                return Err(profile_changed());
            }
            let (profile_lock, copy_lock) = match version {
                SocialVersion::V1 => (&v1_lock, Some(v0_lock)),
                SocialVersion::V0 => (v0_lock, None),
            };
            let current =
                read_own(session, version.profile_path(), MAX_PUBKY_PROFILE_BYTES).await?;
            match &current {
                Some(raw) if content_revision(raw) != expected_revision => {
                    return Err(profile_changed());
                }
                Some(_) => {}
                // With no social v1 profile, readers fall back to the pubky.app
                // (v0) copy, so that copy is the one the revision names.
                None if copy_lock.is_some() => {
                    let copy =
                        read_own(session, PUBKY_PROFILE_PATH, MAX_PUBKY_PROFILE_BYTES).await?;
                    if copy
                        .as_deref()
                        .is_some_and(|raw| content_revision(raw) != expected_revision)
                    {
                        return Err(profile_changed());
                    }
                }
                None => {}
            }
            let storage = session.storage();
            if let Some(copy_lock) = copy_lock {
                match storage.delete_locked(copy_lock).await {
                    Ok(_) => {}
                    Err(e) if is_missing(&e) => {}
                    Err(e) => return Err(lock_error("delete Pubky app (v0) profile", e)),
                }
            }
            if current.is_some() {
                storage
                    .delete_locked(profile_lock)
                    .await
                    .map_err(|e| lock_error("delete Pubky profile", e))?;
            }
            Ok(())
        })
        .await
    })
    .await
}

/// Upload avatar bytes and return the file URI to set as the profile `image`.
///
/// A social v1 identity's avatar is one social v1 file named by its content
/// hash. Otherwise it is a pubky.app (v0) blob plus a file record. An identity
/// with no profile on either layout gets [`PubkyError::InvalidInput`]: publish
/// the profile first. `content_type` is a JPEG, PNG, WebP or GIF type; the
/// bytes are 1 byte to 5 MiB.
pub async fn upload_pubky_app_avatar(
    session_secret: String,
    bytes: Vec<u8>,
    content_type: String,
) -> Result<String, PubkyError> {
    let content_type = avatar_content_type(&content_type)?;
    if bytes.is_empty() || bytes.len() > MAX_PUBKY_APP_AVATAR_BYTES {
        return Err(PubkyError::invalid(format!(
            "Pubky app avatar must be 1 to {MAX_PUBKY_APP_AVATAR_BYTES} bytes"
        )));
    }
    let bytes = bytes::Bytes::from(bytes);
    with_session(&session_secret, |session| {
        upload_avatar_with(session, &bytes, content_type)
    })
    .await
}

async fn upload_avatar_with(
    session: PubkySession,
    bytes: &bytes::Bytes,
    content_type: &'static str,
) -> Result<String, PubkyError> {
    let owner = session.info().public_key().clone();
    new_accounts()?.take(&owner);
    let storage = session.storage();
    let version = own_social_version(&session).await?;
    let has_profile = storage
        .exists(version.profile_path())
        .await
        .map_err(|e| put_error("check the Pubky profile", e))?;
    if !has_profile {
        return Err(PubkyError::invalid(
            "publish the Pubky app profile before its avatar",
        ));
    }
    if version == SocialVersion::V1 {
        let path = format!(
            "{SOCIAL_V1_FILE_PATH_PREFIX}{}",
            social_v1_file_name(bytes, content_type)
        );
        storage
            .put(path.as_str(), bytes.clone())
            .await
            .map_err(|e| put_error("upload Pubky social v1 avatar", e))?;
        return Ok(resource_uri(&owner, &path));
    }

    let size = bytes.len();
    let blob_path = format!("{PUBKY_APP_BLOB_PATH_PREFIX}{}", pubky_app_blob_id(bytes));
    storage
        .put(blob_path.as_str(), bytes.clone())
        .await
        .map_err(|e| put_error("upload Pubky app avatar blob", e))?;
    let created_at = chrono::Utc::now().timestamp_micros();
    let file_path = format!(
        "{PUBKY_APP_FILE_PATH_PREFIX}{}",
        pubky_app_timestamp_id(created_at)
    );
    let file = pubky_app_avatar_file_json(
        &resource_uri(&owner, &blob_path),
        content_type,
        size,
        created_at,
    )?;
    storage
        .put(file_path.as_str(), file)
        .await
        .map_err(|e| put_error("upload Pubky app avatar file", e))?;
    Ok(resource_uri(&owner, &file_path))
}

/// Fetch the public keys (raw z32) an identity follows, sorted.
///
/// Pass `session_secret` when `public_key` is the signed-in identity, to read
/// the layout pubky.app's migration flag picks. Otherwise follows are read
/// from Pubky social v1 when the identity has a profile there, else from
/// pubky.app (v0). More than `max_entries` follows fail with
/// [`PubkyError::InvalidInput`].
pub async fn fetch_pubky_follows(
    public_key: String,
    max_entries: u32,
    session_secret: Option<String>,
) -> Result<Vec<String>, PubkyError> {
    const CONTEXT: &str = "fetch Pubky follows";
    let owner = parse_public_key(&public_key)?;
    let max_entries = max_entries as usize;
    if max_entries == 0 {
        return Err(PubkyError::invalid(format!(
            "{CONTEXT}: entry limit must be greater than zero"
        )));
    }
    let version = match readable_own_social_version(&owner, session_secret.as_deref()).await? {
        Some(version) => version,
        None if fetch_public_with_revision(&owner, SOCIAL_V1_PROFILE_PATH)
            .await?
            .is_some() =>
        {
            SocialVersion::V1
        }
        None => SocialVersion::V0,
    };
    let directory: pubky::PubkyResource = resource_uri(&owner, version.follows_path_prefix())
        .parse()
        .map_err(|e| PubkyError::invalid(format!("{CONTEXT}: {e}")))?;
    let entries = list_all(&directory, LIST_PAGE_LIMIT, max_entries, CONTEXT).await?;
    Ok(follow_keys(entries))
}

/// Every entry of a public directory, read in pages of `page_limit`. More than
/// `max_entries` entries or [`LIST_MAX_PAGES`] pages fail with
/// [`PubkyError::InvalidInput`].
async fn list_all(
    directory: &pubky::PubkyResource,
    page_limit: u16,
    max_entries: usize,
    context: &str,
) -> Result<Vec<pubky::PubkyResource>, PubkyError> {
    let mut entries: Vec<pubky::PubkyResource> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let page = list_page(directory, cursor.as_deref(), page_limit, context).await?;
        // Homeservers may return short pages, so only an empty one ends the list.
        let Some(last) = page.last() else {
            break;
        };
        pages += 1;
        if pages > LIST_MAX_PAGES {
            return Err(PubkyError::invalid(format!(
                "{context}: listing exceeded {LIST_MAX_PAGES} pages"
            )));
        }
        if entries.len() + page.len() > max_entries {
            return Err(PubkyError::invalid(format!(
                "{context}: more than {max_entries} entries"
            )));
        }
        // The homeserver expects a decoded storage cursor, as for directory pages.
        let next = decode_pubky_uri(&last.to_pubky_url(), context)?.into_owned();
        if cursor
            .as_deref()
            .is_some_and(|previous| next.as_str() <= previous)
        {
            return Err(PubkyError::invalid(format!(
                "{context}: directory cursor did not advance"
            )));
        }
        cursor = Some(next);
        entries.extend(page);
    }
    Ok(entries)
}

/// The profile layout of `owner` when it is the identity behind
/// `session_secret` and that session may read pubky.app's migration flag.
async fn readable_own_social_version(
    owner: &PublicKey,
    session_secret: Option<&str>,
) -> Result<Option<SocialVersion>, PubkyError> {
    let Some(session_secret) = session_secret else {
        return Ok(None);
    };
    with_session(session_secret, |session| async move {
        readable_social_version_with(owner, &session).await
    })
    .await
}

async fn readable_social_version_with(
    owner: &PublicKey,
    session: &PubkySession,
) -> Result<Option<SocialVersion>, PubkyError> {
    let flag_capability = parse_capabilities(SOCIAL_V1_MIGRATION_FLAG_CAPABILITY)?;
    if session.info().public_key() != owner
        || !covers(&session_capabilities(session), &flag_capability)
    {
        return Ok(None);
    }
    read_social_version(session).await.map(Some)
}

/// The layout this identity writes its profile and avatar in. The session must
/// hold the profile capabilities, so a session that cannot read the flag signs
/// in again rather than writing a layout pubky.app no longer reads.
async fn own_social_version(session: &PubkySession) -> Result<SocialVersion, PubkyError> {
    require_profile_scope(session)?;
    read_social_version(session).await
}

fn require_profile_scope(session: &PubkySession) -> Result<(), PubkyError> {
    let required = parse_capabilities(PUBKY_APP_PROFILE_SESSION_CAPABILITIES)?;
    if !covers(&session_capabilities(session), &required) {
        return Err(missing_scope());
    }
    Ok(())
}

/// Social v1 once pubky.app's migration flag says so, or once the identity has
/// a social v1 profile without it (pubky.app writes the profile before the
/// flag, and a profile Bitkit created has no flag).
async fn read_social_version(session: &PubkySession) -> Result<SocialVersion, PubkyError> {
    let flag = read_own(
        session,
        SOCIAL_V1_MIGRATION_FLAG_PATH,
        MAX_MIGRATION_FLAG_BYTES,
    )
    .await?;
    if SocialVersion::from_migration_flag(flag.as_deref()) == SocialVersion::V1 {
        return Ok(SocialVersion::V1);
    }
    let has_v1_profile = session
        .storage()
        .exists(SOCIAL_V1_PROFILE_PATH)
        .await
        .map_err(|e| put_error("check Pubky social v1 profile", e))?;
    Ok(if has_v1_profile {
        SocialVersion::V1
    } else {
        SocialVersion::V0
    })
}

/// Whether the identity has anything under `/pub/pubky.app/`, which keeps a
/// first profile on pubky.app (v0) until pubky.app migrates it.
async fn has_pubky_app_data(session: &PubkySession) -> Result<bool, PubkyError> {
    const CONTEXT: &str = "list Pubky app (v0) data";
    // `/pub/` is public, so the bounded reader sees what the session would,
    // without buffering a listing larger than one entry.
    let directory: pubky::PubkyResource =
        resource_uri(session.info().public_key(), PUBKY_APP_PATH_PREFIX)
            .parse()
            .map_err(|e| PubkyError::invalid(format!("{CONTEXT}: {e}")))?;
    Ok(!list_page(&directory, None, 1, CONTEXT).await?.is_empty())
}

/// Read one of the session owner's files through the session, or `None`.
async fn read_own(
    session: &PubkySession,
    path: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, PubkyError> {
    super::session::renew_grant(session).await?;
    match session.storage().get(path).await {
        Ok(response) => read_response(response, max_bytes, "read Pubky file").await,
        Err(e) if is_missing(&e) => Ok(None),
        Err(e) => Err(put_error("read Pubky file", e)),
    }
}

async fn fetch_public_with_revision(
    owner: &PublicKey,
    path: &str,
) -> Result<Option<(Vec<u8>, String)>, PubkyError> {
    const CONTEXT: &str = "fetch Pubky profile";
    let response = match get_pubky()?
        .public_storage()
        .get(resource_uri(owner, path))
        .await
    {
        Ok(response) => response,
        Err(e) if is_missing(&e) => return Ok(None),
        Err(e) => return Err(PubkyError::transport(describe(CONTEXT, &e))),
    };
    Ok(read_response(response, MAX_PUBKY_PROFILE_BYTES, CONTEXT)
        .await?
        .map(|raw| {
            let revision = content_revision(&raw);
            (raw, revision)
        }))
}

fn avatar_content_type(content_type: &str) -> Result<&'static str, PubkyError> {
    match content_type.trim().to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => Ok("image/jpeg"),
        "image/png" => Ok("image/png"),
        "image/webp" => Ok("image/webp"),
        "image/gif" => Ok("image/gif"),
        _ => Err(PubkyError::invalid(format!(
            "unsupported Pubky app avatar content type: {content_type}"
        ))),
    }
}

fn put_error(context: &str, err: pubky::Error) -> PubkyError {
    match super::errors::server_status(&err) {
        Some(401 | 403) => PubkyError::identity(format!(
            "{}; the Pubky session lacks the Pubky app profile capabilities",
            describe(context, &err)
        )),
        _ => PubkyError::transport(describe(context, &err)),
    }
}

fn profile_changed() -> PubkyError {
    PubkyError::concurrent("Pubky profile changed since it was read; reload it and retry")
}

fn resource_uri(owner: &PublicKey, path: &str) -> String {
    format!("pubky://{}{path}", owner.z32())
}

/// The `pubky://<z32>/…` address of `path` under `owner`, given as raw z32 or
/// `pubky`-prefixed text. The Pubky storage parser refuses a bare `<z32>/…`.
pub(crate) fn public_resource(owner: &str, path: &str) -> Result<String, PubkyError> {
    Ok(resource_uri(&super::keys::parse_public_key(owner)?, path))
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}
