//! Permissions domain: tool policy, owner questions, app-device pairings, redaction, and secrets.

pub(crate) mod ask;
pub mod decision;
pub mod desk;
pub mod floor;
pub mod keep;
mod pairing;
pub(crate) mod policy;
pub mod redact;
pub mod secrets;
pub mod words;

pub use pairing::{
    Pairing, PairingId, pairing_by_token, pairing_redeem, pairing_remove, pairing_start, pairings,
};
pub use secrets::{SecretAction, SecretBy, SecretUse, connection_read, secret_use};
