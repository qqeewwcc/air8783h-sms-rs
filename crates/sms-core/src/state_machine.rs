//! Pure connection/heartbeat state machine driven by an injectable [`Clock`].
//!
//! The machine owns no threads, timers, serial ports or child processes. The
//! runtime calls its event methods and its periodic [`ConnectionMachine::tick`];
//! every real transition returns a fresh [`ConnectionSnapshot`] suitable for a
//! `connection.changed` notification. Elapsed-time decisions use only monotonic
//! milliseconds, so wall-clock jumps cannot trigger false reconnects.

use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::connection::{ConnectionReason, ConnectionSnapshot, ConnectionState};
use crate::text::{sanitize_diagnostic_text, DIAGNOSTIC_MAX_SCALARS};
use crate::traits::Clock;

pub const DEFAULT_HEARTBEAT_EXPECTED_MS: u64 = 60_000;
pub const DEFAULT_HEARTBEAT_WARN_AFTER_MS: u64 = 75_000;
pub const DEFAULT_HEARTBEAT_TIMEOUT_MS: u64 = 135_000;
pub const DEFAULT_STABLE_RESET_MS: u64 = 60_000;
pub const DEFAULT_PERMANENT_SAME_FAILURE_LIMIT: u32 = 3;
pub const DEFAULT_BACKOFF_MS: [u64; 6] = [500, 1_000, 2_000, 4_000, 8_000, 15_000];

/// Tunable watchdog/backoff timings. All durations are milliseconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionConfig {
    pub heartbeat_expected_ms: u64,
    pub heartbeat_warn_after_ms: u64,
    pub heartbeat_timeout_ms: u64,
    pub stable_reset_ms: u64,
    pub permanent_same_failure_limit: u32,
    pub backoff_ms: Vec<u64>,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            heartbeat_expected_ms: DEFAULT_HEARTBEAT_EXPECTED_MS,
            heartbeat_warn_after_ms: DEFAULT_HEARTBEAT_WARN_AFTER_MS,
            heartbeat_timeout_ms: DEFAULT_HEARTBEAT_TIMEOUT_MS,
            stable_reset_ms: DEFAULT_STABLE_RESET_MS,
            permanent_same_failure_limit: DEFAULT_PERMANENT_SAME_FAILURE_LIMIT,
            backoff_ms: DEFAULT_BACKOFF_MS.to_vec(),
        }
    }
}

/// Connection state machine. Construct with a [`Clock`] implementation; tests
/// typically share a manual clock so every timer can be advanced instantly.
pub struct ConnectionMachine {
    config: ConnectionConfig,
    clock: Arc<dyn Clock>,
    state: ConnectionState,
    reason: Option<ConnectionReason>,
    port: Option<String>,
    firmware_version: Option<String>,
    since_unix_ms: Option<i64>,
    last_valid_unix_ms: Option<i64>,
    last_valid_mono_ms: Option<u64>,
    last_error: Option<String>,
    backoff_index: usize,
    retry_at_mono_ms: Option<u64>,
    same_failure_reason: Option<ConnectionReason>,
    same_failure_count: u32,
    online_since_mono_ms: Option<u64>,
    connecting_started_mono_ms: Option<u64>,
    stable_reset_done: bool,
    last_alive_n: Option<u64>,
    firmware_boot: u64,
}

impl ConnectionMachine {
    #[must_use]
    pub fn new(config: ConnectionConfig, clock: Arc<dyn Clock>) -> Self {
        Self {
            config,
            clock,
            state: ConnectionState::Stopped,
            reason: None,
            port: None,
            firmware_version: None,
            since_unix_ms: None,
            last_valid_unix_ms: None,
            last_valid_mono_ms: None,
            last_error: None,
            backoff_index: 0,
            retry_at_mono_ms: None,
            same_failure_reason: None,
            same_failure_count: 0,
            online_since_mono_ms: None,
            connecting_started_mono_ms: None,
            stable_reset_done: false,
            last_alive_n: None,
            firmware_boot: 0,
        }
    }

    #[must_use]
    pub fn with_system_clock(config: ConnectionConfig) -> Self {
        Self::new(config, Arc::new(crate::traits::SystemClock::new()))
    }

    #[must_use]
    pub fn state(&self) -> ConnectionState {
        self.state
    }

    #[must_use]
    pub fn reason(&self) -> Option<ConnectionReason> {
        self.reason
    }

    #[must_use]
    pub fn firmware_boot(&self) -> u64 {
        self.firmware_boot
    }

    #[must_use]
    pub fn last_alive_seq(&self) -> Option<u64> {
        self.last_alive_n
    }

    /// Milliseconds until the next backoff retry becomes due, if reconnecting.
    #[must_use]
    pub fn retry_due_in_ms(&self) -> Option<u64> {
        let now = self.clock.monotonic_ms();
        self.retry_at_mono_ms
            .map(|retry_at| retry_at.saturating_sub(now))
    }

    #[must_use]
    pub fn snapshot(&self) -> ConnectionSnapshot {
        ConnectionSnapshot {
            state: self.state,
            reason: self.reason,
            port: self.port.clone(),
            firmware_version: self.firmware_version.clone(),
            since: self.since_unix_ms.and_then(datetime_from_ms),
            last_valid_at: self.last_valid_unix_ms.and_then(datetime_from_ms),
            last_error: self.last_error.clone(),
        }
    }

    fn now(&self) -> (u64, i64) {
        (self.clock.monotonic_ms(), self.clock.now_unix_ms())
    }

    fn mark_valid(&mut self, mono: u64, unix: i64) {
        self.last_valid_mono_ms = Some(mono);
        self.last_valid_unix_ms = Some(unix);
    }

    fn reset_failure_streak(&mut self) {
        self.same_failure_reason = None;
        self.same_failure_count = 0;
    }

    fn enter_connecting(&mut self, port: String, mono: u64, unix: i64) -> ConnectionSnapshot {
        self.state = ConnectionState::Connecting;
        self.reason = None;
        self.port = Some(port);
        self.firmware_version = None;
        self.since_unix_ms = Some(unix);
        self.last_valid_mono_ms = None;
        self.last_valid_unix_ms = None;
        self.last_error = None;
        self.retry_at_mono_ms = None;
        self.online_since_mono_ms = None;
        self.connecting_started_mono_ms = Some(mono);
        self.stable_reset_done = false;
        self.snapshot()
    }

    fn enter_online(&mut self, mono: u64, unix: i64) -> ConnectionSnapshot {
        self.state = ConnectionState::Online;
        self.reason = None;
        self.last_error = None;
        self.since_unix_ms = Some(unix);
        self.retry_at_mono_ms = None;
        self.connecting_started_mono_ms = None;
        self.online_since_mono_ms = Some(mono);
        self.stable_reset_done = false;
        self.reset_failure_streak();
        self.snapshot()
    }

    fn backoff_delay(&mut self) -> u64 {
        if self.config.backoff_ms.is_empty() {
            return 15_000;
        }
        let last_index = self.config.backoff_ms.len() - 1;
        let index = self.backoff_index.min(last_index);
        let delay = self.config.backoff_ms[index];
        if self.backoff_index < last_index {
            self.backoff_index += 1;
        }
        delay
    }

    fn begin_reconnecting(
        &mut self,
        reason: ConnectionReason,
        detail: Option<String>,
        mono: u64,
        unix: i64,
    ) -> Option<ConnectionSnapshot> {
        if matches!(
            self.state,
            ConnectionState::Stopped | ConnectionState::Fault
        ) {
            return None;
        }
        let delay = self.backoff_delay();
        self.state = ConnectionState::Reconnecting;
        self.reason = Some(reason);
        self.since_unix_ms = Some(unix);
        self.last_error = Some(match detail {
            Some(text) if !text.is_empty() => {
                sanitize_diagnostic_text(&text, DIAGNOSTIC_MAX_SCALARS)
            }
            _ => default_error_text(reason).to_owned(),
        });
        self.retry_at_mono_ms = Some(mono.saturating_add(delay));
        self.online_since_mono_ms = None;
        self.connecting_started_mono_ms = None;
        self.stable_reset_done = false;
        Some(self.snapshot())
    }

    fn enter_fault(
        &mut self,
        reason: ConnectionReason,
        detail: Option<String>,
        unix: i64,
    ) -> ConnectionSnapshot {
        self.state = ConnectionState::Fault;
        self.reason = Some(reason);
        self.since_unix_ms = Some(unix);
        self.last_error = Some(match detail {
            Some(text) if !text.is_empty() => {
                sanitize_diagnostic_text(&text, DIAGNOSTIC_MAX_SCALARS)
            }
            _ => default_error_text(reason).to_owned(),
        });
        self.retry_at_mono_ms = None;
        self.online_since_mono_ms = None;
        self.connecting_started_mono_ms = None;
        self.stable_reset_done = false;
        self.snapshot()
    }

    /// User/system start: `Stopped -> Locating`.
    pub fn start(&mut self) -> Option<ConnectionSnapshot> {
        if self.state != ConnectionState::Stopped {
            return None;
        }
        let (_, unix) = self.now();
        self.state = ConnectionState::Locating;
        self.reason = None;
        self.port = None;
        self.firmware_version = None;
        self.since_unix_ms = Some(unix);
        self.last_valid_mono_ms = None;
        self.last_valid_unix_ms = None;
        self.last_error = None;
        self.backoff_index = 0;
        self.retry_at_mono_ms = None;
        self.reset_failure_streak();
        self.online_since_mono_ms = None;
        self.connecting_started_mono_ms = None;
        self.stable_reset_done = false;
        Some(self.snapshot())
    }

    /// Discovery completed while locating. `Some(port)` enters `Connecting`;
    /// `None`/empty stays in `Locating`.
    pub fn on_ports(&mut self, preferred_port: Option<&str>) -> Option<ConnectionSnapshot> {
        if self.state != ConnectionState::Locating {
            return None;
        }
        let port = preferred_port.filter(|value| !value.is_empty())?;
        let (mono, unix) = self.now();
        Some(self.enter_connecting(port.to_owned(), mono, unix))
    }

    /// Firmware `ready` (legitimate business frame). Clears a firmware-error
    /// `Fault`; other fault kinds require explicit [`Self::retry`].
    pub fn on_ready(&mut self, ver: impl Into<String>) -> Option<ConnectionSnapshot> {
        let ver = ver.into();
        let (mono, unix) = self.now();
        match self.state {
            ConnectionState::Connecting => {
                self.mark_valid(mono, unix);
                self.firmware_version = Some(ver);
                Some(self.enter_online(mono, unix))
            }
            ConnectionState::Degraded => {
                self.mark_valid(mono, unix);
                self.firmware_version = Some(ver);
                Some(self.enter_online(mono, unix))
            }
            ConnectionState::Online => {
                self.mark_valid(mono, unix);
                self.firmware_version = Some(ver);
                // Preserve runtime contract: when state does not change,
                // `ready/alive/sms` only update `lastValidAt` silently.
                None
            }
            ConnectionState::Fault if self.reason == Some(ConnectionReason::FirmwareError) => {
                self.mark_valid(mono, unix);
                self.firmware_version = Some(ver);
                Some(self.enter_online(mono, unix))
            }
            _ => None,
        }
    }

    /// Firmware `alive` heartbeat. Sequence rollback is treated as a firmware
    /// reboot generation change, never as a disconnect on its own.
    pub fn on_alive(&mut self, n: Option<u64>) -> Option<ConnectionSnapshot> {
        let (mono, unix) = self.now();
        match self.state {
            ConnectionState::Connecting | ConnectionState::Online | ConnectionState::Degraded => {}
            // `alive` must never clear a Fault, including a firmware error.
            _ => return None,
        }
        self.mark_valid(mono, unix);
        if let Some(value) = n {
            if self.last_alive_n.is_some_and(|previous| value < previous) {
                self.firmware_boot = self.firmware_boot.saturating_add(1);
            }
            self.last_alive_n = Some(value);
        }
        match self.state {
            ConnectionState::Connecting | ConnectionState::Degraded => {
                Some(self.enter_online(mono, unix))
            }
            _ => None,
        }
    }

    /// A successfully parsed `sms` frame. In `Connecting` it refreshes
    /// `last_valid` but does not turn the indicator online; in `Degraded` it
    /// restores `Online`.
    pub fn on_sms(&mut self) -> Option<ConnectionSnapshot> {
        let (mono, unix) = self.now();
        match self.state {
            ConnectionState::Connecting | ConnectionState::Online => {
                self.mark_valid(mono, unix);
                None
            }
            ConnectionState::Degraded => {
                self.mark_valid(mono, unix);
                Some(self.enter_online(mono, unix))
            }
            _ => None,
        }
    }

    /// Explicit firmware `error` event -> `Fault(FIRMWARE_ERROR)`.
    pub fn on_firmware_error(&mut self, msg: Option<&str>) -> Option<ConnectionSnapshot> {
        if !matches!(
            self.state,
            ConnectionState::Connecting | ConnectionState::Online | ConnectionState::Degraded
        ) {
            return None;
        }
        let (_, unix) = self.now();
        let detail = msg
            .filter(|value| !value.trim().is_empty())
            .map(|value| sanitize_diagnostic_text(value, DIAGNOSTIC_MAX_SCALARS));
        Some(self.enter_fault(ConnectionReason::FirmwareError, detail, unix))
    }

    /// Capture child exited unexpectedly.
    pub fn on_child_exit(&mut self, exit_code: Option<i32>) -> Option<ConnectionSnapshot> {
        if !matches!(
            self.state,
            ConnectionState::Connecting | ConnectionState::Online | ConnectionState::Degraded
        ) {
            return None;
        }
        let (mono, unix) = self.now();
        self.reset_failure_streak();
        let detail = exit_code.map(|code| format!("日志抓取进程已退出（代码 {code}）"));
        self.begin_reconnecting(ConnectionReason::ChildExited, detail, mono, unix)
    }

    /// Log stream reached EOF.
    pub fn on_eof(&mut self) -> Option<ConnectionSnapshot> {
        if !matches!(
            self.state,
            ConnectionState::Connecting | ConnectionState::Online | ConnectionState::Degraded
        ) {
            return None;
        }
        let (mono, unix) = self.now();
        self.reset_failure_streak();
        self.begin_reconnecting(ConnectionReason::EndOfStream, None, mono, unix)
    }

    /// Active serial port disappeared.
    pub fn on_port_lost(&mut self) -> Option<ConnectionSnapshot> {
        if !matches!(
            self.state,
            ConnectionState::Connecting | ConnectionState::Online | ConnectionState::Degraded
        ) {
            return None;
        }
        let (mono, unix) = self.now();
        self.reset_failure_streak();
        self.begin_reconnecting(ConnectionReason::PortLost, None, mono, unix)
    }

    /// A recoverable startup/port error. `PORT_BUSY`/`ACCESS_DENIED`/`SPAWN_FAILED`
    /// are counted when identical; reaching the configured limit turns them
    /// into `Fault` instead of retrying forever.
    pub fn on_recoverable_error(&mut self, reason: ConnectionReason) -> Option<ConnectionSnapshot> {
        if matches!(
            self.state,
            ConnectionState::Stopped | ConnectionState::Fault
        ) {
            return None;
        }
        if is_immediate_fault(reason) {
            return self.on_permanent_error(reason, None);
        }
        let (mono, unix) = self.now();
        if is_limited_failure(reason) {
            if self.same_failure_reason == Some(reason) {
                self.same_failure_count = self.same_failure_count.saturating_add(1);
            } else {
                self.same_failure_reason = Some(reason);
                self.same_failure_count = 1;
            }
            if self.same_failure_count >= self.config.permanent_same_failure_limit {
                return Some(self.enter_fault(reason, None, unix));
            }
        } else {
            self.reset_failure_streak();
        }
        self.begin_reconnecting(reason, None, mono, unix)
    }

    /// Immediate unrecoverable error -> `Fault` with a safe readable reason.
    pub fn on_permanent_error(
        &mut self,
        reason: ConnectionReason,
        detail: Option<&str>,
    ) -> Option<ConnectionSnapshot> {
        if self.state == ConnectionState::Stopped {
            return None;
        }
        let (_, unix) = self.now();
        let detail = detail
            .filter(|value| !value.trim().is_empty())
            .map(|value| sanitize_diagnostic_text(value, DIAGNOSTIC_MAX_SCALARS));
        Some(self.enter_fault(reason, detail, unix))
    }

    /// Explicit user retry from `Fault`: reset backoff and go `Locating`.
    pub fn retry(&mut self) -> Option<ConnectionSnapshot> {
        if self.state != ConnectionState::Fault {
            return None;
        }
        let (_, unix) = self.now();
        self.state = ConnectionState::Locating;
        self.reason = None;
        self.port = None;
        self.firmware_version = None;
        self.since_unix_ms = Some(unix);
        self.last_valid_mono_ms = None;
        self.last_valid_unix_ms = None;
        self.last_error = None;
        self.backoff_index = 0;
        self.retry_at_mono_ms = None;
        self.reset_failure_streak();
        self.online_since_mono_ms = None;
        self.connecting_started_mono_ms = None;
        self.stable_reset_done = false;
        Some(self.snapshot())
    }

    /// User/system shutdown from any non-stopped state. No timers remain armed.
    pub fn shutdown(&mut self) -> Option<ConnectionSnapshot> {
        if self.state == ConnectionState::Stopped {
            return None;
        }
        let (_, unix) = self.now();
        self.state = ConnectionState::Stopped;
        self.reason = None;
        self.port = None;
        self.firmware_version = None;
        self.since_unix_ms = Some(unix);
        self.last_valid_mono_ms = None;
        self.last_valid_unix_ms = None;
        self.last_error = None;
        self.backoff_index = 0;
        self.retry_at_mono_ms = None;
        self.reset_failure_streak();
        self.online_since_mono_ms = None;
        self.connecting_started_mono_ms = None;
        self.stable_reset_done = false;
        Some(self.snapshot())
    }

    /// Watchdog tick. Handles heartbeat degradation/timeout, backoff expiry and
    /// backoff reset after the configured stable-online period.
    pub fn tick(&mut self) -> Option<ConnectionSnapshot> {
        let (mono, unix) = self.now();
        match self.state {
            ConnectionState::Reconnecting => {
                if self.retry_at_mono_ms.is_some_and(|at| mono >= at) {
                    self.state = ConnectionState::Locating;
                    self.reason = None;
                    self.port = None;
                    self.firmware_version = None;
                    self.since_unix_ms = Some(unix);
                    self.last_error = None;
                    self.retry_at_mono_ms = None;
                    Some(self.snapshot())
                } else {
                    None
                }
            }
            ConnectionState::Connecting => {
                let started = self
                    .connecting_started_mono_ms
                    .or(self.last_valid_mono_ms)
                    .unwrap_or(mono);
                if mono.saturating_sub(started) > self.config.heartbeat_timeout_ms {
                    self.reset_failure_streak();
                    self.begin_reconnecting(ConnectionReason::HeartbeatTimeout, None, mono, unix)
                } else {
                    None
                }
            }
            ConnectionState::Online => {
                let last = self.last_valid_mono_ms.unwrap_or(mono);
                let elapsed = mono.saturating_sub(last);
                if elapsed > self.config.heartbeat_timeout_ms {
                    self.reset_failure_streak();
                    return self.begin_reconnecting(
                        ConnectionReason::HeartbeatTimeout,
                        None,
                        mono,
                        unix,
                    );
                }
                if elapsed > self.config.heartbeat_warn_after_ms {
                    self.state = ConnectionState::Degraded;
                    self.reason = None;
                    self.last_error = None;
                    self.since_unix_ms = Some(unix);
                    self.online_since_mono_ms = None;
                    self.stable_reset_done = false;
                    return Some(self.snapshot());
                }
                if !self.stable_reset_done
                    && self.online_since_mono_ms.is_some_and(|since| {
                        mono.saturating_sub(since) >= self.config.stable_reset_ms
                    })
                {
                    self.backoff_index = 0;
                    self.stable_reset_done = true;
                }
                None
            }
            ConnectionState::Degraded => {
                let last = self.last_valid_mono_ms.unwrap_or(mono);
                if mono.saturating_sub(last) > self.config.heartbeat_timeout_ms {
                    self.reset_failure_streak();
                    self.begin_reconnecting(ConnectionReason::HeartbeatTimeout, None, mono, unix)
                } else {
                    None
                }
            }
            ConnectionState::Stopped | ConnectionState::Locating | ConnectionState::Fault => None,
        }
    }
}

fn datetime_from_ms(ms: i64) -> Option<DateTime<Utc>> {
    DateTime::<Utc>::from_timestamp_millis(ms)
}

fn is_immediate_fault(reason: ConnectionReason) -> bool {
    matches!(
        reason,
        ConnectionReason::CliMissing
            | ConnectionReason::CliIntegrity
            | ConnectionReason::FirmwareError
            | ConnectionReason::DbCorrupt
            | ConnectionReason::InvalidConfig
    )
}

fn is_limited_failure(reason: ConnectionReason) -> bool {
    matches!(
        reason,
        ConnectionReason::PortBusy | ConnectionReason::AccessDenied | ConnectionReason::SpawnFailed
    )
}

fn default_error_text(reason: ConnectionReason) -> &'static str {
    match reason {
        ConnectionReason::HeartbeatTimeout => "长时间未收到合法心跳或短信帧",
        ConnectionReason::ChildExited => "日志抓取进程已退出",
        ConnectionReason::EndOfStream => "日志流已结束",
        ConnectionReason::PortLost => "设备端口已断开",
        ConnectionReason::PortBusy => "串口被其他程序占用，请关闭旧程序后重试",
        ConnectionReason::AccessDenied => "无法访问串口设备",
        ConnectionReason::SpawnFailed => "无法启动日志抓取进程",
        ConnectionReason::CliMissing => "缺少本地日志解码器",
        ConnectionReason::CliIntegrity => "本地日志解码器完整性校验失败",
        ConnectionReason::FirmwareError => "固件报告错误",
        ConnectionReason::DbCorrupt => "本地数据库损坏",
        ConnectionReason::InvalidConfig => "配置无效",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

    use super::*;

    struct ManualClock {
        mono_ms: AtomicU64,
        unix_ms: AtomicI64,
    }

    impl ManualClock {
        fn new() -> Self {
            Self {
                mono_ms: AtomicU64::new(1_000),
                unix_ms: AtomicI64::new(1_700_000_000_000),
            }
        }
        fn advance(&self, ms: u64) {
            self.mono_ms.fetch_add(ms, Ordering::Relaxed);
            self.unix_ms.fetch_add(ms as i64, Ordering::Relaxed);
        }
    }

    impl Clock for ManualClock {
        fn now_unix_ms(&self) -> i64 {
            self.unix_ms.load(Ordering::Relaxed)
        }
        fn monotonic_ms(&self) -> u64 {
            self.mono_ms.load(Ordering::Relaxed)
        }
    }

    fn setup() -> (ConnectionMachine, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new());
        let cfg = ConnectionConfig {
            heartbeat_expected_ms: 100,
            heartbeat_warn_after_ms: 250,
            heartbeat_timeout_ms: 400,
            stable_reset_ms: 200,
            permanent_same_failure_limit: 3,
            backoff_ms: vec![100, 200, 400],
        };
        (ConnectionMachine::new(cfg, clock.clone()), clock)
    }

    fn reconnect_to_connecting(
        m: &mut ConnectionMachine,
        clock: &ManualClock,
        wait: u64,
        port: &str,
    ) {
        clock.advance(wait);
        assert_eq!(m.tick().unwrap().state, ConnectionState::Locating);
        let s = m.on_ports(Some(port)).unwrap();
        assert_eq!(
            (s.state, s.port.as_deref()),
            (ConnectionState::Connecting, Some(port))
        );
    }

    #[test]
    fn ready_and_alive_reach_online_but_alive_cannot_clear_fault() {
        let (mut m, clock) = setup();
        assert_eq!(m.start().unwrap().state, ConnectionState::Locating);
        assert_eq!(
            m.on_ports(Some("COM3")).unwrap().state,
            ConnectionState::Connecting
        );
        let online = m.on_alive(Some(5)).unwrap();
        assert_eq!(
            (online.state, online.reason, online.firmware_version),
            (ConnectionState::Online, None, None)
        );
        assert!(online.last_valid_at.is_some());
        assert_eq!((m.last_alive_seq(), m.firmware_boot()), (Some(5), 0));
        clock.advance(50);
        assert!(m.on_ready("1.2.3").is_none());
        assert_eq!(m.snapshot().firmware_version.as_deref(), Some("1.2.3"));
        assert!(m.on_alive(Some(1)).is_none());
        assert_eq!(m.firmware_boot(), 1);
        let fault = m.on_firmware_error(Some("sensor fail")).unwrap();
        assert_eq!(
            (fault.state, fault.reason, fault.last_error.as_deref()),
            (
                ConnectionState::Fault,
                Some(ConnectionReason::FirmwareError),
                Some("sensor fail")
            )
        );
        assert_eq!(m.retry_due_in_ms(), None);
        assert!(m.on_alive(Some(2)).is_none());
        assert_eq!(
            (m.state(), m.reason(), m.last_alive_seq()),
            (
                ConnectionState::Fault,
                Some(ConnectionReason::FirmwareError),
                Some(1)
            )
        );
        let rec = m.on_ready("1.2.4").unwrap();
        assert_eq!(
            (
                rec.state,
                rec.reason,
                rec.firmware_version.as_deref(),
                rec.last_error
            ),
            (ConnectionState::Online, None, Some("1.2.4"), None)
        );
    }

    #[test]
    fn connecting_times_out_blocks_stale_online_and_handles_exit_or_eof() {
        let (mut m, clock) = setup();
        assert_eq!(m.start().unwrap().state, ConnectionState::Locating);
        assert!(m.start().is_none());
        assert!(
            m.on_ready("1.0").is_none()
                && m.on_alive(Some(1)).is_none()
                && m.on_ports(Some("")).is_none()
        );
        assert_eq!(
            m.on_ports(Some("COM4")).unwrap().state,
            ConnectionState::Connecting
        );
        assert!(m.start().is_none());
        clock.advance(200);
        assert!(m.on_sms().is_none() && m.state() == ConnectionState::Connecting);
        clock.advance(200);
        assert!(m.tick().is_none());
        clock.advance(1);
        let to = m.tick().unwrap();
        assert_eq!(
            (to.state, to.reason, m.retry_due_in_ms()),
            (
                ConnectionState::Reconnecting,
                Some(ConnectionReason::HeartbeatTimeout),
                Some(100)
            )
        );
        assert!(m.on_ready("1.0").is_none() && m.on_alive(Some(2)).is_none());
        reconnect_to_connecting(&mut m, &clock, 100, "COM4");
        let exit = m.on_child_exit(Some(7)).unwrap();
        assert_eq!(
            (exit.state, exit.reason, m.retry_due_in_ms()),
            (
                ConnectionState::Reconnecting,
                Some(ConnectionReason::ChildExited),
                Some(200)
            )
        );
        assert!(exit
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("日志抓取进程已退出") && e.contains('7')));
        reconnect_to_connecting(&mut m, &clock, 200, "COM4");
        let eof = m.on_eof().unwrap();
        assert_eq!(
            (
                eof.state,
                eof.reason,
                eof.last_error.as_deref(),
                m.retry_due_in_ms()
            ),
            (
                ConnectionState::Reconnecting,
                Some(ConnectionReason::EndOfStream),
                Some("日志流已结束"),
                Some(400)
            )
        );
    }

    #[test]
    fn firmware_vs_recoverable_errors_and_sanitized_reason() {
        let (mut m, _) = setup();
        assert_eq!(m.start().unwrap().state, ConnectionState::Locating);
        assert_eq!(
            m.on_ports(Some("COM5")).unwrap().state,
            ConnectionState::Connecting
        );
        let raw = format!("err\0\x1b\r\n{}", "x".repeat(DIAGNOSTIC_MAX_SCALARS + 50));
        let fw = m.on_firmware_error(Some(raw.as_str())).unwrap();
        assert_eq!(
            (fw.state, fw.reason, m.retry_due_in_ms()),
            (
                ConnectionState::Fault,
                Some(ConnectionReason::FirmwareError),
                None
            )
        );
        let err = fw.last_error.as_deref().unwrap();
        assert!(
            !err.is_empty()
                && err.chars().count() == DIAGNOSTIC_MAX_SCALARS + 1
                && err.ends_with('…')
        );
        assert!(!err
            .chars()
            .any(|c| matches!(c, '\0' | '\x1b' | '\r' | '\n')));
        assert_eq!(m.on_ready("1.0").unwrap().state, ConnectionState::Online);
        assert_eq!(
            m.on_firmware_error(Some(" \t\r\n "))
                .unwrap()
                .last_error
                .as_deref(),
            Some("固件报告错误")
        );
        assert_eq!(m.on_ready("1.0").unwrap().state, ConnectionState::Online);
        let imm = m
            .on_recoverable_error(ConnectionReason::FirmwareError)
            .unwrap();
        assert_eq!(
            (imm.state, imm.reason, m.retry_due_in_ms()),
            (
                ConnectionState::Fault,
                Some(ConnectionReason::FirmwareError),
                None
            )
        );
        assert_eq!(m.retry().unwrap().state, ConnectionState::Locating);
        let r1 = m.on_recoverable_error(ConnectionReason::PortBusy).unwrap();
        assert_eq!(
            (r1.state, r1.reason, m.retry_due_in_ms()),
            (
                ConnectionState::Reconnecting,
                Some(ConnectionReason::PortBusy),
                Some(100)
            )
        );
        let r2 = m.on_recoverable_error(ConnectionReason::PortBusy).unwrap();
        assert_eq!(
            (r2.state, m.retry_due_in_ms()),
            (ConnectionState::Reconnecting, Some(200))
        );
        let r3 = m.on_recoverable_error(ConnectionReason::PortBusy).unwrap();
        assert_eq!(
            (r3.state, r3.reason, m.retry_due_in_ms()),
            (
                ConnectionState::Fault,
                Some(ConnectionReason::PortBusy),
                None
            )
        );
        assert!(m.on_ready("1.0").is_none() && m.state() == ConnectionState::Fault);
    }

    #[test]
    fn backoff_grows_and_resets_only_after_stable_online_duration() {
        let (mut m, clock) = setup();
        assert_eq!(m.start().unwrap().state, ConnectionState::Locating);
        assert_eq!(
            m.on_ports(Some("COM6")).unwrap().state,
            ConnectionState::Connecting
        );
        let s1 = m.on_port_lost().unwrap();
        assert_eq!(
            (s1.state, s1.reason, m.retry_due_in_ms()),
            (
                ConnectionState::Reconnecting,
                Some(ConnectionReason::PortLost),
                Some(100)
            )
        );
        reconnect_to_connecting(&mut m, &clock, 100, "COM6");
        assert_eq!(
            (m.on_eof().unwrap().state, m.retry_due_in_ms()),
            (ConnectionState::Reconnecting, Some(200))
        );
        reconnect_to_connecting(&mut m, &clock, 200, "COM6");
        let online = m.on_ready("2.0").unwrap();
        assert_eq!(
            (online.state, online.firmware_version.as_deref()),
            (ConnectionState::Online, Some("2.0"))
        );
        clock.advance(199);
        assert!(m.on_alive(Some(1)).is_none() && m.tick().is_none());
        assert_eq!(
            (m.on_port_lost().unwrap().state, m.retry_due_in_ms()),
            (ConnectionState::Reconnecting, Some(400))
        );
        reconnect_to_connecting(&mut m, &clock, 400, "COM6");
        assert_eq!(
            (m.on_port_lost().unwrap().state, m.retry_due_in_ms()),
            (ConnectionState::Reconnecting, Some(400))
        );
        reconnect_to_connecting(&mut m, &clock, 400, "COM6");
        assert_eq!(m.on_ready("2.1").unwrap().state, ConnectionState::Online);
        clock.advance(100);
        assert!(m.on_alive(Some(2)).is_none());
        clock.advance(100);
        assert!(m.tick().is_none());
        let reset = m.on_port_lost().unwrap();
        assert_eq!(
            (reset.state, reset.reason, m.retry_due_in_ms()),
            (
                ConnectionState::Reconnecting,
                Some(ConnectionReason::PortLost),
                Some(100)
            )
        );
    }

    #[test]
    fn shutdown_reaches_stopped_and_ignores_subsequent_events() {
        let (mut m, clock) = setup();
        assert_eq!(m.start().unwrap().state, ConnectionState::Locating);
        assert_eq!(
            m.on_ports(Some("COM7")).unwrap().state,
            ConnectionState::Connecting
        );
        assert_eq!(m.on_ready("3.0").unwrap().state, ConnectionState::Online);
        assert_eq!(
            (m.on_child_exit(Some(1)).unwrap().state, m.retry_due_in_ms()),
            (ConnectionState::Reconnecting, Some(100))
        );
        let stopped = m.shutdown().unwrap();
        assert_eq!(
            (
                stopped.state,
                stopped.reason,
                stopped.port,
                stopped.firmware_version,
                stopped.last_valid_at,
                stopped.last_error
            ),
            (ConnectionState::Stopped, None, None, None, None, None),
        );
        assert_eq!(m.retry_due_in_ms(), None);
        clock.advance(1_000);
        assert!(
            m.shutdown().is_none()
                && m.on_ports(Some("COM7")).is_none()
                && m.on_ready("3.1").is_none()
        );
        assert!(
            m.on_alive(Some(9)).is_none()
                && m.on_sms().is_none()
                && m.on_firmware_error(Some("boom")).is_none()
        );
        assert!(
            m.on_child_exit(Some(2)).is_none()
                && m.on_eof().is_none()
                && m.on_port_lost().is_none()
        );
        assert!(m.on_recoverable_error(ConnectionReason::PortBusy).is_none());
        assert!(m
            .on_permanent_error(ConnectionReason::CliMissing, Some("missing"))
            .is_none());
        assert!(m.retry().is_none() && m.tick().is_none());
        let snap = m.snapshot();
        assert_eq!(
            (
                snap.state,
                snap.reason,
                snap.port,
                snap.firmware_version,
                snap.last_valid_at,
                snap.last_error,
                m.retry_due_in_ms()
            ),
            (ConnectionState::Stopped, None, None, None, None, None, None),
        );
    }
}
