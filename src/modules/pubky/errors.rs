#[derive(uniffi::Error, thiserror::Error, Debug, Clone)]
#[non_exhaustive]
pub enum PubkyError {
    #[error("Invalid capabilities: {reason}")]
    InvalidCapabilities { reason: String },

    #[error("Auth flow failed: {reason}")]
    AuthFailed { reason: String },

    #[error("No active auth flow")]
    NoActiveFlow,

    #[error("Resolution failed: {reason}")]
    ResolutionFailed { reason: String },

    #[error("Fetch failed: {reason}")]
    FetchFailed { reason: String },

    #[error("Profile not found")]
    ProfileNotFound,

    #[error("Profile parse failed: {reason}")]
    ProfileParseFailed { reason: String },

    #[error("Key error: {reason}")]
    KeyError { reason: String },

    #[error("Write failed: {reason}")]
    WriteFailed { reason: String },

    /// The input or the data read from a homeserver breaks a protocol rule:
    /// an invalid URI, auth URL or profile field, or a response over its size
    /// limit. Retrying the same call fails again.
    #[error("Invalid input: {reason}")]
    InvalidInput { reason: String },

    /// The request is valid but refused by a safety rule, such as an auth URL
    /// whose capabilities or client ID differ from the expected ones, or a
    /// signup that would move the identity to another homeserver.
    #[error("Refused: {reason}")]
    Refused { reason: String },

    /// The Pubky identity, its session or its key cannot do this: a missing or
    /// expired grant, a grant for another client ID, a session without the
    /// needed capabilities, or a key that does not match the session.
    #[error("Identity error: {reason}")]
    Identity { reason: String },

    /// The homeserver refused the signup code as missing, malformed, unknown or
    /// already used. Ask the user for a code; a malformed code can be a typo.
    #[error("Signup code rejected")]
    SignupCodeRejected,

    /// The network failed, or the homeserver or PKARR answered with an error
    /// that may pass. Retry later.
    #[error("Transport failed: {reason}")]
    Transport { reason: String },

    /// The resource changed since it was read, or another writer holds its
    /// lock. Read it again and retry.
    #[error("Concurrent update: {reason}")]
    ConcurrentUpdate { reason: String },
}

impl PubkyError {
    pub(crate) fn invalid(reason: impl Into<String>) -> Self {
        Self::InvalidInput {
            reason: reason.into(),
        }
    }

    pub(crate) fn refused(reason: impl Into<String>) -> Self {
        Self::Refused {
            reason: reason.into(),
        }
    }

    pub(crate) fn identity(reason: impl Into<String>) -> Self {
        Self::Identity {
            reason: reason.into(),
        }
    }

    pub(crate) fn transport(reason: impl Into<String>) -> Self {
        Self::Transport {
            reason: reason.into(),
        }
    }

    pub(crate) fn concurrent(reason: impl Into<String>) -> Self {
        Self::ConcurrentUpdate {
            reason: reason.into(),
        }
    }
}

/// Describe a Pubky client failure without its message, which can carry
/// private paths, session tokens, signup codes or untrusted response bodies.
pub(crate) fn describe(context: &str, err: &pubky::Error) -> String {
    use pubky::errors::RequestError;
    let category = match err {
        pubky::Error::Request(RequestError::Server { status, .. }) => {
            return format!("{context} (HTTP {})", status.as_u16());
        }
        pubky::Error::Request(RequestError::Transport(e)) if e.is_timeout() => "request timeout",
        pubky::Error::Request(RequestError::Transport(e)) if e.is_connect() => "connection failure",
        pubky::Error::Request(RequestError::Transport(_)) => "transport failure",
        pubky::Error::Request(RequestError::Validation { .. }) => "invalid request",
        pubky::Error::Request(RequestError::DecodeJson { .. }) => "invalid response",
        pubky::Error::Pkarr(_) => "PKARR failure",
        pubky::Error::Authentication(_) => "authentication failure",
        _ => "Pubky client failure",
    };
    format!("{context} ({category})")
}

/// Whether the same request may succeed later: a transport failure, a 5xx,
/// 408 or 429 answer, or a retryable PKARR failure.
pub(crate) fn is_retryable(err: &pubky::Error) -> bool {
    use pubky::errors::RequestError;
    match err {
        pubky::Error::Request(RequestError::Transport(_)) => true,
        pubky::Error::Request(RequestError::Server { status, .. }) => {
            status.is_server_error()
                || *status == pubky::StatusCode::TOO_MANY_REQUESTS
                || *status == pubky::StatusCode::REQUEST_TIMEOUT
        }
        pubky::Error::Pkarr(e) => e.is_retryable(),
        _ => false,
    }
}

pub(crate) fn server_status(err: &pubky::Error) -> Option<u16> {
    match err {
        pubky::Error::Request(pubky::errors::RequestError::Server { status, .. }) => {
            Some(status.as_u16())
        }
        _ => None,
    }
}

pub(crate) fn is_not_found(err: &pubky::Error) -> bool {
    matches!(server_status(err), Some(404 | 410))
}

/// [`PubkyError::Transport`] when retrying may help, else [`PubkyError::Identity`].
pub(crate) fn retryable_or_identity(context: &str, err: pubky::Error) -> PubkyError {
    if is_retryable(&err) {
        PubkyError::transport(describe(context, &err))
    } else {
        PubkyError::identity(describe(context, &err))
    }
}
