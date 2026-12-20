#![forbid(unsafe_code)]
//! Pure shared contracts for the Air8783H SMS rewrite.
//!
//! Foundation scope: domain/DTO types, SMSPC wire shapes, connection vocabulary,
//! IPC envelopes/events, send capability and quote shapes, and small ports for
//! deterministic tests. Parser repair, the connection state machine, quote
//! issuance and persistence are intentionally not implemented in this crate yet.

pub mod connection;
pub mod dto;
pub mod error;
pub mod ingest;
pub mod ipc;
pub mod model;
pub mod parser;
pub mod planning;
pub mod send;
pub mod smspc;
pub mod state_machine;
pub mod text;
pub mod time;
pub mod traits;

pub use connection::*;
pub use dto::*;
pub use error::*;
pub use ingest::*;
pub use ipc::*;
pub use model::*;
pub use parser::*;
pub use planning::*;
pub use send::*;
pub use smspc::*;
pub use state_machine::*;
pub use text::*;
pub use time::*;
pub use traits::*;
