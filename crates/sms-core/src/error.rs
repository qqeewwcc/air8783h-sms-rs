//! Minimal core error surface for port traits.
//!
//! Parser diagnostics, storage errors and RPC errors have their own dedicated
//! types so transport/UI layers do not have to depend on daemon internals.

use thiserror::Error;

/// Errors returned directly by small `sms-core` ports such as [`crate::EventSink`].
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("event sink is closed")]
    SinkClosed,
    #[error("core operation is not implemented yet: {0}")]
    Unimplemented(&'static str),
    #[error("invalid input: {0}")]
    InvalidInput(String),
}
