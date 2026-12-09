//! Uniform Resources used by QR-based hardware wallets.
//!
//! This module owns UR framing and registry payloads. Camera scanning and QR
//! rendering remain application concerns.

mod decoder;
mod encoding;
mod error;
mod jade;
mod passport;
mod types;

const MAX_FRAGMENT_COUNT: usize = 1_000;
const MAX_FRAME_LENGTH: usize = 4_096;

pub use decoder::UrDecoder;
pub(crate) use encoding::encode_registry_item;
pub use encoding::ur_encode_crypto_psbt;
pub use error::UrError;
pub use jade::jade_parse_account_export;
pub use passport::passport_parse_account_export;
pub use types::{PassportAccount, PassportAccountExport, UrDecoderStatus, UrPayload};
