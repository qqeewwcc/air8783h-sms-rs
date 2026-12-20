#![deny(unsafe_op_in_unsafe_fn)]
//! Durable pure-Rust storage (redb ACID B-tree) with idempotent inbound
//! ingestion, legacy import and atomic CSV/TXT compatibility export.

pub mod atomic;
pub mod codec;
pub mod error;
pub mod export;
pub mod legacy;
pub mod store;
pub mod timezone;

pub use error::{StorageError, StorageResult};
pub use legacy::{
    LegacyCsvParse, LegacyCsvRow, LegacyFileDigest, LegacyImportOptions, LegacyImportOutcome,
    LegacyImportReport, LegacyRejectedRow, LegacySourceDigests,
};
pub use store::{
    JobCreateOutcome, JobTransition, PartTransition, PartsTransition, RedbStore, StoreSnapshot,
};
