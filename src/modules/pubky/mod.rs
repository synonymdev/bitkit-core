mod android;
mod auth;
mod client;
mod companion_claim;
mod errors;
mod grant;
mod grant_request;
#[cfg(test)]
mod identity_tests;
#[cfg(test)]
pub(crate) use identity_tests::CLIENT_CONFIG;
mod keys;
mod lock;
mod new_accounts;
#[cfg(test)]
mod new_profile_tests;
mod prepared_sign_up;
#[cfg(test)]
mod prepared_sign_up_tests;
mod profile;
mod profile_json;
#[cfg(test)]
mod read_limit_tests;
mod resolve;
mod revoke_grants;
mod session;
#[cfg(test)]
mod session_tests;
#[cfg(test)]
mod shop_tests;
#[cfg(test)]
mod tests;

pub use auth::*;
pub(crate) use client::drop_prepared_sign_up;
pub use client::{default_pubky_client_config, pubky_configure_client, PubkyClientConfig};
pub use companion_claim::*;
pub use errors::PubkyError;
pub use grant::{
    pubky_approve_grant_auth, pubky_discard_prepared_grant_sign_up, pubky_grant_sign_in,
    pubky_grant_sign_up, pubky_import_grant_session, pubky_prepare_grant_sign_up,
    pubky_republish_identity, pubky_revoke_grant_session, pubky_session_is_current,
    PubkyGrantSession,
};
pub use grant_request::{
    pubky_await_grant_auth, pubky_cancel_grant_auth, pubky_start_grant_auth, PubkyGrantAuthRequest,
};
pub use keys::*;
pub(crate) use profile::fetch_public_file_if_any;
pub use profile::*;
pub use profile_json::PubkyProfileUpdate;
pub use resolve::*;
pub use revoke_grants::pubky_revoke_grants_for_path;
pub use session::*;
