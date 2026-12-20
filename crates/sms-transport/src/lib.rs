// Windows Job Object FFI is confined to the small reviewed `windows_job`
// module in process.rs; every other target retains the hard forbid.
#![cfg_attr(not(windows), forbid(unsafe_code))]
//! Transport ports, real Windows discovery/CLI process source and scripted
//! test doubles.
//!
//! `LogSource` yields raw bytes so UTF-8 decoding, SMSPC parsing and state
//! transitions stay in the shared `sms-core` contracts. The production source
//! only ever manages its own child process (`luatos-cli.exe`); there is no
//! network/MQTT transport and no write channel to the modem.

use std::collections::VecDeque;

use sms_core::ConnectionReason;
use thiserror::Error;

pub mod discovery;
pub mod g1_flow;
pub mod g1_job;
pub mod g1_protocol;
pub mod g1_provider;
pub mod g1_serial;
#[cfg(windows)]
pub mod g1_store;
pub mod hash;
pub mod process;

pub use discovery::{
    parse_discovery_json, select_port, PortSelection, WindowsDeviceDiscovery, PREFERRED_INTERFACE,
    TARGET_VID_PID,
};
pub use hash::{
    sha256_bytes, sha256_file, sha256_hex, sha256_parts, verify_file_sha256,
    BUNDLED_LUATOS_CLI_SHA256,
};
pub use process::{
    luatos_cli_args, LineAssembler, LuatosCliConfig, LuatosCliSource, ProcessConfig,
    ProcessLogSource, DEFAULT_BAUD, DEFAULT_KILL_WAIT_TIMEOUT, DEFAULT_MAX_LINE_BYTES,
    DEFAULT_READ_POLL_TIMEOUT, DEFAULT_STDERR_KEEP_BYTES,
};

/// One candidate port from Windows device discovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredPort {
    /// Port name such as `COM3` (assignments are dynamic and never hard-coded).
    pub port_name: String,
    /// Hardware id/PnP path when available, e.g. containing `MI_02`.
    pub hardware_id: Option<String>,
    /// True when this port satisfies the preferred MI_02 log-interface rule.
    pub preferred: bool,
}

impl DiscoveredPort {
    #[must_use]
    pub fn new(port_name: impl Into<String>, hardware_id: Option<String>, preferred: bool) -> Self {
        Self {
            port_name: port_name.into(),
            hardware_id,
            preferred,
        }
    }
}

/// Transport-layer failures. Messages must be safe for diagnostics and must
/// never include raw device output, message bodies or credentials.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum TransportError {
    #[error("device discovery failed: {0}")]
    Discovery(String),
    #[error("log source I/O failed: {0}")]
    Io(String),
    #[error("log line exceeded the maximum size of {limit} bytes")]
    LineTooLong { limit: usize },
    #[error("no complete line within {timeout_ms} ms")]
    ReadTimeout { timeout_ms: u64 },
    #[error("failed to start log source: {0}")]
    SpawnFailed(String),
    #[error("log decoder executable is missing: {0}")]
    CliMissing(String),
    #[error("log decoder integrity check failed: {0}")]
    CliIntegrity(String),
    #[error("access to the device or decoder was denied")]
    AccessDenied,
    #[error("serial port is busy")]
    PortBusy,
}

impl TransportError {
    /// Safe machine-readable category for structured logs/UI diagnostics.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Discovery(_) => "DISCOVERY_FAILED",
            Self::Io(_) => "SOURCE_IO",
            Self::LineTooLong { .. } => "LINE_TOO_LONG",
            Self::ReadTimeout { .. } => "READ_TIMEOUT",
            Self::SpawnFailed(_) => "SPAWN_FAILED",
            Self::CliMissing(_) => "CLI_MISSING",
            Self::CliIntegrity(_) => "CLI_INTEGRITY",
            Self::AccessDenied => "ACCESS_DENIED",
            Self::PortBusy => "PORT_BUSY",
        }
    }
}

/// Port discovery boundary. Production implements Windows device-tree
/// enumeration; tests use [`MockDeviceDiscovery`].
pub trait DeviceDiscovery: Send + Sync {
    fn discover(&self) -> Result<Vec<DiscoveredPort>, TransportError>;
}

/// Scripted discovery double. Can be switched between ports and an error.
#[derive(Clone, Debug)]
pub struct MockDeviceDiscovery {
    result: Result<Vec<DiscoveredPort>, TransportError>,
}

impl MockDeviceDiscovery {
    #[must_use]
    pub fn available(ports: Vec<DiscoveredPort>) -> Self {
        Self { result: Ok(ports) }
    }

    #[must_use]
    pub fn failing(error: TransportError) -> Self {
        Self { result: Err(error) }
    }

    pub fn set_available(&mut self, ports: Vec<DiscoveredPort>) {
        self.result = Ok(ports);
    }

    pub fn set_failure(&mut self, error: TransportError) {
        self.result = Err(error);
    }
}

impl Default for MockDeviceDiscovery {
    fn default() -> Self {
        Self::available(Vec::new())
    }
}

impl DeviceDiscovery for MockDeviceDiscovery {
    fn discover(&self) -> Result<Vec<DiscoveredPort>, TransportError> {
        self.result.clone()
    }
}

/// Streaming log source. `Ok(None)` means clean EOF; scripted I/O failures are
/// returned as `Err` so the daemon can classify/reconnect without guessing.
///
/// Implementations must only ever terminate their own child process/handle.
pub trait LogSource: Send {
    /// Return the next raw stdout line, without the trailing CR/LF.
    fn next_line(&mut self) -> Result<Option<Vec<u8>>, TransportError>;
}

/// Sanitised stderr summary: byte counts and fixed category names only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StderrSummary {
    pub total_bytes: u64,
    pub kept_bytes: usize,
    pub categories: Vec<&'static str>,
}

/// Optional lifecycle hooks for managed child-process log sources.
///
/// `MockLogSource` uses the defaults; real sources report the exit code and
/// sanitised stderr category for reconnect/fault classification.
pub trait ManagedLogSource: LogSource {
    fn exit_code(&mut self) -> Option<i32> {
        None
    }

    fn error_category(&mut self) -> Option<ConnectionReason> {
        None
    }

    fn stderr_summary(&self) -> Option<StderrSummary> {
        None
    }
}

/// Scripted in-memory [`LogSource`] for parser/state-machine tests.
#[derive(Clone, Debug, Default)]
pub struct MockLogSource {
    script: VecDeque<Result<Vec<u8>, TransportError>>,
    eof: bool,
    exit_code: Option<i32>,
    error_category: Option<ConnectionReason>,
}

impl MockLogSource {
    /// Create a source that yields each provided line in order and then EOF.
    #[must_use]
    pub fn new<I, L>(lines: I) -> Self
    where
        I: IntoIterator<Item = L>,
        L: Into<Vec<u8>>,
    {
        Self {
            script: lines.into_iter().map(|line| Ok(line.into())).collect(),
            eof: false,
            exit_code: None,
            error_category: None,
        }
    }

    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Script the exit code reported once EOF is reached.
    #[must_use]
    pub fn with_exit_code(mut self, code: i32) -> Self {
        self.exit_code = Some(code);
        self
    }

    /// Script a sanitised stderr failure category reported at EOF.
    #[must_use]
    pub fn with_error_category(mut self, category: ConnectionReason) -> Self {
        self.error_category = Some(category);
        self
    }

    pub fn push_line(&mut self, line: impl Into<Vec<u8>>) {
        self.script.push_back(Ok(line.into()));
    }

    pub fn push_error(&mut self, error: TransportError) {
        self.script.push_back(Err(error));
    }

    /// Number of scripted items not yet consumed (EOF is not counted).
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.script.len()
    }
}

impl LogSource for MockLogSource {
    fn next_line(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        if self.eof {
            return Ok(None);
        }
        match self.script.pop_front() {
            Some(item) => item.map(Some),
            None => {
                self.eof = true;
                Ok(None)
            }
        }
    }
}

impl ManagedLogSource for MockLogSource {
    fn exit_code(&mut self) -> Option<i32> {
        self.exit_code
    }

    fn error_category(&mut self) -> Option<ConnectionReason> {
        self.error_category
    }
}
