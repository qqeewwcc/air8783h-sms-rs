//! Connection vocabulary shared by the state machine, snapshots and events.
//!
//! Full transition enforcement and timer handling are deliberately left to the
//! `sms-core` state-machine implementation milestone.

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The seven externally visible connection phases from `docs/architecture.md` §5.2.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Stopped,
    Locating,
    Connecting,
    Online,
    Degraded,
    Reconnecting,
    Fault,
}

impl ConnectionState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Locating => "locating",
            Self::Connecting => "connecting",
            Self::Online => "online",
            Self::Degraded => "degraded",
            Self::Reconnecting => "reconnecting",
            Self::Fault => "fault",
        }
    }
}

impl fmt::Display for ConnectionState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Machine-readable causes for `Reconnecting` and `Fault`.
///
/// `lastError` carries the human-readable, privacy-safe explanation. This enum
/// must never be constructed from raw device messages containing credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ConnectionReason {
    HeartbeatTimeout,
    ChildExited,
    EndOfStream,
    PortLost,
    PortBusy,
    AccessDenied,
    SpawnFailed,
    CliMissing,
    CliIntegrity,
    FirmwareError,
    DbCorrupt,
    InvalidConfig,
}

impl ConnectionReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HeartbeatTimeout => "HEARTBEAT_TIMEOUT",
            Self::ChildExited => "CHILD_EXITED",
            Self::EndOfStream => "END_OF_STREAM",
            Self::PortLost => "PORT_LOST",
            Self::PortBusy => "PORT_BUSY",
            Self::AccessDenied => "ACCESS_DENIED",
            Self::SpawnFailed => "SPAWN_FAILED",
            Self::CliMissing => "CLI_MISSING",
            Self::CliIntegrity => "CLI_INTEGRITY",
            Self::FirmwareError => "FIRMWARE_ERROR",
            Self::DbCorrupt => "DB_CORRUPT",
            Self::InvalidConfig => "INVALID_CONFIG",
        }
    }
}

impl fmt::Display for ConnectionReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// `connection` object embedded in snapshots and `connection.changed` events.
///
/// Field names match `docs/architecture.md` §7.4. `reason` is an optional,
/// omitted-when-absent additive field for machine-readable causes; the original
/// documented fields are unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionSnapshot {
    pub state: ConnectionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ConnectionReason>,
    pub port: Option<String>,
    pub firmware_version: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub last_valid_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

impl Default for ConnectionSnapshot {
    fn default() -> Self {
        Self::stopped()
    }
}

impl ConnectionSnapshot {
    /// Initial state before discovery starts.
    #[must_use]
    pub const fn stopped() -> Self {
        Self {
            state: ConnectionState::Stopped,
            reason: None,
            port: None,
            firmware_version: None,
            since: None,
            last_valid_at: None,
            last_error: None,
        }
    }
}
