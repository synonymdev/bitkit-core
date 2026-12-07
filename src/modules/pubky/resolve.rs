use std::borrow::Cow;

use pubky::{PubkyResource, StatusCode};

use super::client::get_pubky;
use super::errors::{describe, is_not_found, PubkyError};

/// Hard cap for [`fetch_pubky_file_bounded`].
pub const MAX_PUBKY_FILE_BYTES: u64 = 5 * 1024 * 1024;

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

/// Fetch a public resource from a `pubky://` URI and return its raw bytes.
pub async fn fetch_pubky_file(uri: String) -> Result<Vec<u8>, PubkyError> {
    let pubky = get_pubky()?;

    let response = pubky
        .public_storage()
        .get(&uri)
        .await
        .map_err(|e| PubkyError::FetchFailed {
            reason: e.to_string(),
        })?;

    let bytes = response
        .bytes()
        .await
        .map_err(|e| PubkyError::FetchFailed {
            reason: e.to_string(),
        })?;

    Ok(bytes.to_vec())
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
    const CONTEXT: &str = "fetch Pubky file";
    let resource = parse_resource(&uri, CONTEXT)?;
    let max_bytes = max_bytes.min(MAX_PUBKY_FILE_BYTES) as usize;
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
    let storage = get_pubky()?.public_storage();
    let mut request = storage
        .list(directory.clone())
        .map_err(|e| PubkyError::transport(describe(CONTEXT, &e)))?
        .shallow(true)
        .limit(limit);
    if let Some(cursor) = cursor.as_ref() {
        // The homeserver expects a decoded storage cursor inside the query value.
        request = request.cursor(decode_pubky_uri(&cursor.to_pubky_url(), CONTEXT)?.as_ref());
    }
    let entries = match request.send().await {
        Ok(entries) => entries,
        Err(e) if is_not_found(&e) => return Ok(Vec::new()),
        Err(e) => return Err(PubkyError::transport(describe(CONTEXT, &e))),
    };
    directory_page(&directory, cursor.as_ref(), limit, entries)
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
