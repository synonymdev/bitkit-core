use std::borrow::Cow;

use pubky::{PubkyResource, StatusCode};
use url::Url;

use super::client::get_pubky;
use super::errors::{describe, is_not_found, PubkyError};

/// Hard cap for [`fetch_pubky_file_bounded`].
pub const MAX_PUBKY_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// The most [`fetch_pubky_file`] reads: 100 MiB, the largest file pubky.app allows.
const MAX_PUBKY_APP_FILE_BYTES: usize = pubky_app_specs::VALIDATION_LIMITS.max_blob_size_bytes;

/// Convert a `pubky://` URI to its `https://_pubky.<z32>/…` transport URL.
pub fn resolve_pubky_url(uri: String) -> Result<String, PubkyError> {
    let url = pubky::resolve_pubky(&uri).map_err(|e| PubkyError::ResolutionFailed {
        reason: e.to_string(),
    })?;
    Ok(url.to_string())
}

/// Fetch a public resource from a `pubky://` URI and return as a UTF-8 string.
pub async fn fetch_pubky_file_string(uri: String) -> Result<String, PubkyError> {
    let bytes = fetch_pubky_file(uri).await?;
    String::from_utf8(bytes).map_err(|e| PubkyError::FetchFailed {
        reason: e.to_string(),
    })
}

/// Fetch a public resource from a `pubky://` URI and return its raw bytes, at
/// most 100 MiB. A larger body fails with [`PubkyError::FetchFailed`].
pub async fn fetch_pubky_file(uri: String) -> Result<Vec<u8>, PubkyError> {
    let pubky = get_pubky()?;

    let response = pubky
        .public_storage()
        .get(&uri)
        .await
        .map_err(|e| PubkyError::FetchFailed {
            reason: e.to_string(),
        })?;

    read_found(response, MAX_PUBKY_APP_FILE_BYTES, "fetch Pubky file").await
}

/// Fetch a public `pubky://` file, refusing bodies over a byte limit.
///
/// Returns `None` for a missing file. The limit is the smaller of `max_bytes`
/// and 5 MiB; a larger successful body fails with [`PubkyError::InvalidInput`]
/// and is dropped as soon as it passes the limit. Pass URIs returned by
/// [`list_pubky_directory_page`] unchanged (paths are percent-encoded).
pub async fn fetch_pubky_file_bounded(
    uri: String,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, PubkyError> {
    fetch_public_resource(&uri, max_bytes.min(MAX_PUBKY_FILE_BYTES) as usize).await
}

/// Callers choose the bound from the specific data format. The exported
/// general-purpose file reader retains its smaller cap.
pub(crate) async fn fetch_public_resource(
    uri: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, PubkyError> {
    const CONTEXT: &str = "fetch Pubky file";
    let resource = parse_resource(uri, CONTEXT)?;
    match get_pubky()?.public_storage().get(resource).await {
        Ok(response) => read_response(response, max_bytes, CONTEXT).await,
        Err(e) if is_not_found(&e) => Ok(None),
        Err(e) => Err(PubkyError::transport(describe(CONTEXT, &e))),
    }
}

/// List one page of the immediate children of a public Pubky directory.
///
/// `uri` names a `/pub/` directory ending in `/`, owned by any identity.
/// `limit` is 1 to 100. Pass the last returned URI as `cursor` for the next
/// page and stop at an empty page; homeservers may return fewer entries than
/// asked. A missing directory is an empty page. URIs in and out use
/// percent-encoded paths.
pub async fn list_pubky_directory_page(
    uri: String,
    cursor: Option<String>,
    limit: u16,
) -> Result<Vec<String>, PubkyError> {
    const CONTEXT: &str = "list Pubky directory";
    let (directory, cursor) = directory_request(&uri, cursor.as_deref(), limit)?;
    let cursor_value = cursor
        .as_ref()
        .map(|cursor| decode_pubky_uri(&cursor.to_pubky_url(), CONTEXT).map(Cow::into_owned))
        .transpose()?;
    let entries = list_page(&directory, cursor_value.as_deref(), limit, CONTEXT).await?;
    directory_page(&directory, cursor.as_ref(), limit, entries)
}

/// Longest directory entry line read from a homeserver, in bytes.
const MAX_LIST_LINE_BYTES: usize = 4096;

/// One shallow page of a public directory listing, or an empty page for a
/// missing directory.
///
/// pubky's own list call reads the whole response before counting entries, so
/// this reads at most `limit` entries' worth of bytes. `cursor` is the decoded
/// storage cursor the homeserver expects.
pub(super) async fn list_page(
    directory: &PubkyResource,
    cursor: Option<&str>,
    limit: u16,
    context: &str,
) -> Result<Vec<PubkyResource>, PubkyError> {
    let url = list_url(directory, cursor, limit, context)?;
    let request = get_pubky()?
        .client()
        .request_async(pubky::Method::GET, url)
        .await
        .map_err(|e| PubkyError::transport(describe(context, &e)))?;
    let response = request
        .send()
        .await
        .map_err(|e| PubkyError::transport(format!("{context}: {}", e.without_url())))?;
    read_page(response, limit, context).await
}

/// Read one page of a listing, at most `limit` entries' worth of bytes, or an
/// empty page for a missing directory.
pub(super) async fn read_page(
    response: reqwest13::Response,
    limit: u16,
    context: &str,
) -> Result<Vec<PubkyResource>, PubkyError> {
    let max_bytes = usize::from(limit) * MAX_LIST_LINE_BYTES;
    let Some(body) = read_response(response, max_bytes, context).await? else {
        return Ok(Vec::new());
    };
    parse_listing(&body, limit, context)
}

/// The homeserver URL for one shallow page of `directory`, built as Pubky's own
/// listing builds it, so escaped path segments stay escaped once.
pub(super) fn list_url(
    directory: &PubkyResource,
    cursor: Option<&str>,
    limit: u16,
    context: &str,
) -> Result<Url, PubkyError> {
    let mut url = directory
        .to_transport_url()
        .map_err(|e| PubkyError::invalid(format!("{context}: {e}")))?;
    {
        let mut query = url.query_pairs_mut();
        query.append_key_only("shallow");
        query.append_pair("limit", &limit.to_string());
        if let Some(cursor) = cursor {
            query.append_pair("cursor", cursor);
        }
    }
    Ok(url)
}

/// Parse a homeserver listing body: one `pubky://` or transport URL per line,
/// at most `limit` of them.
pub(super) fn parse_listing(
    body: &[u8],
    limit: u16,
    context: &str,
) -> Result<Vec<PubkyResource>, PubkyError> {
    let body = std::str::from_utf8(body)
        .map_err(|_| PubkyError::invalid(format!("{context}: listing is not UTF-8")))?;
    let mut entries = Vec::new();
    for line in body.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if entries.len() == usize::from(limit) {
            return Err(PubkyError::invalid(format!(
                "{context}: response exceeds the requested entry limit"
            )));
        }
        let entry = if line.starts_with("http://") || line.starts_with("https://") {
            url::Url::parse(line)
                .ok()
                .and_then(|url| PubkyResource::from_transport_url(&url).ok())
        } else {
            line.parse().ok()
        };
        entries.push(
            entry.ok_or_else(|| {
                PubkyError::invalid(format!("{context}: invalid directory entry"))
            })?,
        );
    }
    Ok(entries)
}

/// Read a successful response body of at most `max_bytes`, or `None` for 404/410.
pub(crate) async fn read_response(
    mut response: reqwest13::Response,
    max_bytes: usize,
    context: &str,
) -> Result<Option<Vec<u8>>, PubkyError> {
    let status = response.status();
    if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
        return Ok(None);
    }
    if !status.is_success() {
        // Never read or keep an attacker-controlled error body.
        return Err(PubkyError::transport(format!("{context}: HTTP {status}")));
    }
    let too_large =
        || PubkyError::invalid(format!("{context}: response exceeds {max_bytes} bytes"));
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| PubkyError::transport(format!("{context}: {}", e.without_url())))?
    {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Some(bytes))
}

/// [`read_response`] for the calls that report every failed read, a missing
/// file included, as [`PubkyError::FetchFailed`].
pub(super) async fn read_found(
    response: reqwest13::Response,
    max_bytes: usize,
    context: &str,
) -> Result<Vec<u8>, PubkyError> {
    let reason = match read_response(response, max_bytes, context).await {
        Ok(Some(bytes)) => return Ok(bytes),
        Ok(None) => format!("{context}: not found"),
        Err(e) => e.to_string(),
    };
    Err(PubkyError::FetchFailed { reason })
}

/// Percent-decode a `pubky://` URI for [`PubkyResource`], which encodes paths itself.
///
/// Decoded backslashes and ASCII control characters are refused, because URL
/// parsing could read them differently and change the addressed resource.
pub(crate) fn decode_pubky_uri<'a>(
    uri: &'a str,
    context: &str,
) -> Result<Cow<'a, str>, PubkyError> {
    let decoded = percent_encoding::percent_decode_str(uri)
        .decode_utf8()
        .map_err(|_| PubkyError::invalid(format!("{context}: URI must be valid UTF-8")))?;
    if decoded
        .bytes()
        .any(|byte| byte == b'\\' || byte.is_ascii_control())
    {
        return Err(PubkyError::invalid(format!(
            "{context}: URI must not contain backslashes or control characters"
        )));
    }
    Ok(decoded)
}

fn parse_resource(uri: &str, context: &str) -> Result<PubkyResource, PubkyError> {
    decode_pubky_uri(uri, context)?
        .parse::<PubkyResource>()
        .map_err(|e| PubkyError::invalid(format!("{context}: invalid Pubky URI: {e}")))
}

fn directory_error(message: &str) -> PubkyError {
    PubkyError::invalid(format!("list Pubky directory: {message}"))
}

fn is_directory_child(directory: &PubkyResource, entry: &PubkyResource) -> bool {
    directory.owner == entry.owner
        && entry
            .path
            .as_str()
            .strip_prefix(directory.path.as_str())
            .is_some_and(|suffix| !suffix.is_empty() && !suffix.trim_end_matches('/').contains('/'))
}

fn directory_request(
    uri: &str,
    cursor: Option<&str>,
    limit: u16,
) -> Result<(PubkyResource, Option<PubkyResource>), PubkyError> {
    const CONTEXT: &str = "list Pubky directory";
    let directory: PubkyResource = decode_pubky_uri(uri, CONTEXT)?
        .parse()
        .map_err(|_| directory_error("invalid URI"))?;
    if !directory.path.as_str().starts_with("/pub/") || !directory.path.as_str().ends_with('/') {
        return Err(directory_error(
            "URI must name a public directory ending in /",
        ));
    }
    if !(1..=100).contains(&limit) {
        return Err(directory_error("entry limit must be between 1 and 100"));
    }
    let cursor = cursor
        .map(|uri| {
            let entry: PubkyResource = decode_pubky_uri(uri, CONTEXT)?
                .parse()
                .map_err(|_| directory_error("invalid cursor"))?;
            if !is_directory_child(&directory, &entry) {
                return Err(directory_error(
                    "cursor must be a child of the requested directory",
                ));
            }
            Ok(entry)
        })
        .transpose()?;
    Ok((directory, cursor))
}

pub(super) fn directory_page(
    directory: &PubkyResource,
    cursor: Option<&PubkyResource>,
    limit: u16,
    entries: Vec<PubkyResource>,
) -> Result<Vec<String>, PubkyError> {
    if entries.len() > usize::from(limit) {
        return Err(directory_error(
            "response exceeds the requested entry limit",
        ));
    }
    // Homeserver order is decoded storage-path byte order, not URI order.
    let storage_key = |entry: &PubkyResource| {
        percent_encoding::percent_decode_str(entry.path.as_str()).collect::<Vec<_>>()
    };
    let mut previous = cursor.map(storage_key);
    let mut result = Vec::with_capacity(entries.len());
    for entry in entries {
        if !is_directory_child(directory, &entry) {
            return Err(directory_error(
                "response contains an entry outside the requested directory",
            ));
        }
        let key = storage_key(&entry);
        if previous.as_ref().is_some_and(|previous| key <= *previous) {
            return Err(directory_error("directory cursor did not advance"));
        }
        previous = Some(key);
        result.push(entry.to_pubky_url());
    }
    Ok(result)
}
