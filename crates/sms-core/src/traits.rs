//! Small ports that allow deterministic unit tests without real hardware,
//! wall-clock sleeps, serial ports, SQLite or a running daemon.

use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::error::CoreError;
use crate::ipc::ServerNotification;
use crate::model::{InboundMessage, InboundWrite, MarkReadRequest, MarkReadResult};

/// Wall-clock and monotonic time behind one injection point.
///
/// Production uses [`SystemClock`]; tests provide a manual clock and advance
/// both readings to exercise heartbeat, backoff, quote expiry and ack timeouts.
pub trait Clock: Send + Sync {
    /// UTC epoch milliseconds for timestamps persisted/exposed by the daemon.
    fn now_unix_ms(&self) -> i64;
    /// Monotonic milliseconds for timers; must not jump with wall-clock changes.
    fn monotonic_ms(&self) -> u64;
}

/// OS-backed clock. Monotonic time is measured from first use of this process.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl SystemClock {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Clock for SystemClock {
    fn now_unix_ms(&self) -> i64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
            Err(_) => 0,
        }
    }

    fn monotonic_ms(&self) -> u64 {
        static START: OnceLock<Instant> = OnceLock::new();
        let elapsed = START.get_or_init(Instant::now).elapsed();
        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
    }
}

/// Narrow storage port used by the receive/ingest path.
///
/// Production is implemented by `sms-storage`; tests use an in-memory mock.
/// The full query/job port will be added alongside the storage implementation
/// instead of being guessed in the foundation milestone.
pub trait MessageStore: Send + Sync {
    type Error: std::error::Error + Send + Sync + 'static;

    /// Atomically deduplicate by `device_msg_id`, persist a new inbound message
    /// and return the updated conversation summary. A duplicate must not write
    /// a second message or produce a notification.
    fn apply_inbound(&self, inbound: InboundMessage) -> Result<InboundWrite, Self::Error>;

    /// Clear unread state for one conversation (or through an inclusive row id).
    fn mark_read(&self, request: MarkReadRequest) -> Result<MarkReadResult, Self::Error>;
}

/// Sink for already-sequenced daemon notifications. The daemon's serial publish
/// pump owns `revision` assignment; subscribers/mocks only transport or record.
pub trait EventSink: Send + Sync {
    fn publish(&self, notification: ServerNotification) -> Result<(), CoreError>;
}
