//! Real child-process log source for `luatos-cli.exe log view-binary ...`.
//!
//! Properties enforced here:
//! - no shell (`Command::new(program).args(...)`), stdin null, stdout/stderr
//!   piped, no console window;
//! - stdout is split into byte lines in bounded memory (default 128 KiB/line);
//!   oversized lines are reported once and skipped until the next newline;
//! - `next_line` polls with a bounded timeout so the supervisor watchdog keeps
//!   ticking while the child is silent; timeouts are non-fatal;
//! - stderr is kept in a bounded ring buffer and only sanitised categories are
//!   exposed (never raw content);
//! - only the exact `Child` handle created here is ever killed, and only on
//!   `Drop`/channel shutdown; no process-name enumeration or global kill.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sms_core::ConnectionReason;

use crate::hash::verify_file_sha256;
use crate::{LogSource, ManagedLogSource, StderrSummary, TransportError};

/// Default maximum raw line size (excluding trailing CR/LF): 128 KiB.
pub const DEFAULT_MAX_LINE_BYTES: usize = 128 * 1024;
/// Default amount of stderr retained for local sanitised classification.
pub const DEFAULT_STDERR_KEEP_BYTES: usize = 4 * 1024;
/// Default timeout for one `next_line` poll.
pub const DEFAULT_READ_POLL_TIMEOUT: Duration = Duration::from_millis(250);
/// Maximum time `Drop` waits for the owned child to exit after `kill`.
pub const DEFAULT_KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
/// Default bounded capacity of the stdout line channel for backpressure.
pub const DEFAULT_LINE_CHANNEL_CAPACITY: usize = 64;
/// Maximum grace window to drain stderr after stdout EOF or child exit.
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
/// Verified baud rate for the Air8783H USB log interface.
pub const DEFAULT_BAUD: u32 = 2_000_000;

/// One event emitted by [`LineAssembler`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssembledLine {
    Line(Vec<u8>),
    TooLong { limit: usize },
}

/// Incremental byte-line splitter with a hard per-line cap.
#[derive(Clone, Debug)]
pub struct LineAssembler {
    buffer: Vec<u8>,
    max_line_bytes: usize,
    discarding: bool,
}

impl LineAssembler {
    #[must_use]
    pub fn new(max_line_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            max_line_bytes: max_line_bytes.max(1),
            discarding: false,
        }
    }

    /// Feed an arbitrary byte chunk; complete lines and cap violations are
    /// appended to `out`. A line ending in `\r\n` has both bytes removed.
    pub fn feed(&mut self, chunk: &[u8], out: &mut Vec<AssembledLine>) {
        for &byte in chunk {
            if self.discarding {
                if byte == b'\n' {
                    self.discarding = false;
                }
                continue;
            }
            if byte == b'\n' {
                let mut line = std::mem::take(&mut self.buffer);
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                if line.len() > self.max_line_bytes {
                    out.push(AssembledLine::TooLong {
                        limit: self.max_line_bytes,
                    });
                } else {
                    out.push(AssembledLine::Line(line));
                }
                continue;
            }
            self.buffer.push(byte);
            let limit = self.max_line_bytes + usize::from(byte == b'\r');
            if self.buffer.len() > limit {
                self.buffer.clear();
                self.discarding = true;
                out.push(AssembledLine::TooLong {
                    limit: self.max_line_bytes,
                });
            }
        }
    }

    /// Flush at EOF: emit a final non-empty unterminated line.
    pub fn finish(&mut self, out: &mut Vec<AssembledLine>) {
        if self.discarding {
            self.discarding = false;
            self.buffer.clear();
            return;
        }
        if self.buffer.is_empty() {
            return;
        }
        let mut line = std::mem::take(&mut self.buffer);
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line.len() > self.max_line_bytes {
            out.push(AssembledLine::TooLong {
                limit: self.max_line_bytes,
            });
        } else {
            out.push(AssembledLine::Line(line));
        }
    }
}

/// Sanitised stderr classifier. Raw bytes are never retained.
#[derive(Debug)]
struct StderrRing {
    keep_bytes: usize,
    kept_bytes: usize,
    total_bytes: u64,
    access_denied_state: [usize; ACCESS_DENIED_PATTERNS.len()],
    port_busy_state: [usize; PORT_BUSY_PATTERNS.len()],
    access_denied: bool,
    port_busy: bool,
}

impl StderrRing {
    fn new(keep_bytes: usize) -> Self {
        Self {
            keep_bytes,
            kept_bytes: 0,
            total_bytes: 0,
            access_denied_state: [0; ACCESS_DENIED_PATTERNS.len()],
            port_busy_state: [0; PORT_BUSY_PATTERNS.len()],
            access_denied: false,
            port_busy: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(chunk.len() as u64);
        self.kept_bytes = self
            .kept_bytes
            .saturating_add(chunk.len())
            .min(self.keep_bytes);
        if self.access_denied && self.port_busy {
            return;
        }
        for &raw in chunk {
            let byte = raw.to_ascii_lowercase();
            if !self.access_denied
                && feed_patterns(byte, &ACCESS_DENIED_PATTERNS, &mut self.access_denied_state)
            {
                self.access_denied = true;
                self.access_denied_state = [0; ACCESS_DENIED_PATTERNS.len()];
            }
            if !self.port_busy
                && feed_patterns(byte, &PORT_BUSY_PATTERNS, &mut self.port_busy_state)
            {
                self.port_busy = true;
                self.port_busy_state = [0; PORT_BUSY_PATTERNS.len()];
            }
            if self.access_denied && self.port_busy {
                break;
            }
        }
    }

    fn summary(&self) -> StderrSummary {
        let mut categories = Vec::new();
        if self.access_denied {
            categories.push("ACCESS_DENIED");
        }
        if self.port_busy {
            categories.push("PORT_BUSY");
        }
        StderrSummary {
            total_bytes: self.total_bytes,
            kept_bytes: self.kept_bytes,
            categories,
        }
    }

    fn connection_reason(&self) -> Option<ConnectionReason> {
        if self.access_denied {
            Some(ConnectionReason::AccessDenied)
        } else if self.port_busy {
            Some(ConnectionReason::PortBusy)
        } else {
            None
        }
    }
}

const ACCESS_DENIED_PATTERNS: [&[u8]; 6] = [
    b"access is denied",
    b"access denied",
    b"permission denied",
    b"unauthorizedaccess",
    "拒绝访问".as_bytes(),
    &[0xBE, 0xDC, 0xBE, 0xF8, 0xB7, 0xC3, 0xCE, 0xCA], // GBK/CP936: 拒绝访问
];
const PORT_BUSY_PATTERNS: [&[u8]; 10] = [
    b"port is busy",
    b"port busy",
    b"resource busy",
    b"already in use",
    b"being used",
    b"occupied",
    "占用".as_bytes(),
    "正在使用".as_bytes(),
    &[0xD5, 0xBC, 0xD3, 0xC3],                         // GBK/CP936: 占用
    &[0xD5, 0xFD, 0xD4, 0xDA, 0xCA, 0xB9, 0xD3, 0xC3], // GBK/CP936: 正在使用
];

fn advance_pattern(pattern: &[u8], matched: &mut usize, byte: u8) -> bool {
    loop {
        if *matched < pattern.len() && byte == pattern[*matched] {
            *matched += 1;
            return *matched == pattern.len();
        }
        if *matched == 0 {
            return false;
        }
        let mut next = *matched - 1;
        while next > 0 && pattern[..next] != pattern[*matched - next..*matched] {
            next -= 1;
        }
        *matched = next;
    }
}

fn feed_patterns(byte: u8, patterns: &[&[u8]], states: &mut [usize]) -> bool {
    let mut hit = false;
    for (pattern, matched) in patterns.iter().zip(states.iter_mut()) {
        if advance_pattern(pattern, matched, byte) {
            hit = true;
        }
    }
    hit
}

#[derive(Debug)]
enum LineMsg {
    Line(Vec<u8>),
    TooLong { limit: usize },
    Io(String),
    Eof,
}

/// Configuration for a spawned log-source process.
#[derive(Clone, Debug)]
pub struct ProcessConfig {
    pub max_line_bytes: usize,
    pub stderr_keep_bytes: usize,
    pub read_poll_timeout: Duration,
    pub kill_wait_timeout: Duration,
}

impl Default for ProcessConfig {
    fn default() -> Self {
        Self {
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            stderr_keep_bytes: DEFAULT_STDERR_KEEP_BYTES,
            read_poll_timeout: DEFAULT_READ_POLL_TIMEOUT,
            kill_wait_timeout: DEFAULT_KILL_WAIT_TIMEOUT,
        }
    }
}

struct DoneSignal(Sender<()>);

impl Drop for DoneSignal {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

struct ManagedThread {
    handle: JoinHandle<()>,
    done: Receiver<()>,
}

impl ManagedThread {
    fn wait_done(&self, timeout: Duration) -> bool {
        matches!(
            self.done.recv_timeout(timeout),
            Ok(()) | Err(RecvTimeoutError::Disconnected)
        )
    }

    fn join_bounded(self, timeout: Duration) {
        if self.wait_done(timeout) {
            let _ = self.handle.join();
        }
    }
}

fn kill_and_reap(child: &mut Child, deadline: Instant) -> Option<Option<i32>> {
    if matches!(child.try_wait(), Ok(None)) {
        let _ = child.kill();
    }
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.code()),
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            _ => {
                // One last bounded attempt; never escalate to global kills.
                let _ = child.kill();
                return None;
            }
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows_job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    use crate::TransportError;

    /// Owned, unnamed, non-inheritable Job Object (`KILL_ON_JOB_CLOSE`).
    pub(super) struct JobObject(HANDLE);

    // SAFETY: Job Object handles are process-wide (not thread-affine).
    unsafe impl Send for JobObject {}
    // SAFETY: Only `Drop` (`&mut self`) closes the handle; no `&self` mutation.
    unsafe impl Sync for JobObject {}

    impl JobObject {
        pub(super) fn create_and_assign(child: &Child) -> Result<Self, TransportError> {
            // SAFETY: Null attributes/name create an unnamed, non-inheritable job.
            let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if handle.is_null() {
                // SAFETY: Reads calling thread's last Win32 error code.
                let code = unsafe { GetLastError() };
                return Err(TransportError::SpawnFailed(format!(
                    "CreateJobObjectW failed: win32 error {code}"
                )));
            }
            let job = Self(handle);

            // SAFETY: All-zero bytes are valid for this plain Win32 limit struct.
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let info_len =
                u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                    .map_err(|_| {
                        TransportError::SpawnFailed("job limit struct size overflow".to_owned())
                    })?;

            // SAFETY: `job.0` is valid and `info` lives for the call with length `info_len`.
            let configured = unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    ptr::addr_of!(info).cast::<c_void>(),
                    info_len,
                )
            };
            if configured == 0 {
                // SAFETY: Reads calling thread's last Win32 error code.
                let code = unsafe { GetLastError() };
                return Err(TransportError::SpawnFailed(format!(
                    "SetInformationJobObject failed: win32 error {code}"
                )));
            }

            // SAFETY: `job.0` is valid and `child` stays alive during this call.
            let assigned = unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) };
            if assigned == 0 {
                // SAFETY: Reads calling thread's last Win32 error code.
                let code = unsafe { GetLastError() };
                return Err(TransportError::SpawnFailed(format!(
                    "AssignProcessToJobObject failed: win32 error {code}"
                )));
            }
            Ok(job)
        }
    }

    #[cfg(test)]
    impl JobObject {
        pub(super) fn process_ids(&self) -> Result<Vec<u32>, u32> {
            use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
            use windows_sys::Win32::System::JobObjects::{
                JobObjectBasicProcessIdList as PidClass, QueryInformationJobObject,
                JOBOBJECT_BASIC_PROCESS_ID_LIST as PidList,
            };
            let (mut b, sz) = (vec![0usize; 64], std::mem::size_of::<usize>());
            let hdr = 8usize.div_ceil(sz);
            loop {
                let (len, mut ret) = (u32::try_from(b.len() * sz).unwrap_or(u32::MAX), 0u32);
                if unsafe {
                    QueryInformationJobObject(
                        self.0,
                        PidClass,
                        b.as_mut_ptr().cast::<c_void>(),
                        len,
                        &mut ret,
                    )
                } == 0
                {
                    let e = unsafe { GetLastError() };
                    if e == ERROR_MORE_DATA && b.len() < 4096 {
                        b.resize(b.len() * 2, 0);
                        continue;
                    }
                    return Err(e);
                }
                let n =
                    unsafe { (*b.as_ptr().cast::<PidList>()).NumberOfProcessIdsInList as usize };
                return Ok(b[hdr..hdr + n.min(b.len().saturating_sub(hdr))]
                    .iter()
                    .filter_map(|&p| u32::try_from(p).ok())
                    .collect());
            }
        }
    }

    impl Drop for JobObject {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is uniquely owned and closed once here;
                // closing the last handle terminates all processes in the job.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }
}

/// Owned child process plus its bounded stdout/stderr pump.
pub struct ProcessLogSource {
    child: Option<Child>,
    #[cfg(windows)]
    job: Option<windows_job::JobObject>,
    line_rx: Option<Receiver<LineMsg>>,
    stderr: Arc<Mutex<StderrRing>>,
    stdout_thread: Option<ManagedThread>,
    stderr_thread: Option<ManagedThread>,
    read_timeout: Duration,
    kill_wait_timeout: Duration,
    exit_code: Option<i32>,
    exit_code_checked: bool,
    stderr_exit_drained: bool,
    eof: bool,
    child_pid: u32,
}

impl ProcessLogSource {
    /// Spawn an arbitrary program/argument vector for diagnostics and tests.
    /// The production path uses [`LuatosCliSource::spawn`].
    pub fn spawn_with_program(
        program: &Path,
        args: &[OsString],
        config: ProcessConfig,
    ) -> Result<Self, TransportError> {
        if !program.is_file() {
            return Err(TransportError::CliMissing(format!(
                "executable not found: {}",
                program.display()
            )));
        }
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().map_err(classify_spawn_error)?;
        let child_pid = child.id();
        #[cfg(windows)]
        let job = match windows_job::JobObject::create_and_assign(&child) {
            Ok(job) => job,
            Err(error) => {
                // Clean up only the exact child spawned here; never leak it.
                let _ = kill_and_reap(&mut child, Instant::now() + config.kill_wait_timeout);
                return Err(error);
            }
        };
        let (line_tx, line_rx) = mpsc::sync_channel(DEFAULT_LINE_CHANNEL_CAPACITY);
        let stderr_ring = Arc::new(Mutex::new(StderrRing::new(config.stderr_keep_bytes)));
        let mut source = Self {
            child: Some(child),
            #[cfg(windows)]
            job: Some(job),
            line_rx: Some(line_rx),
            stderr: Arc::clone(&stderr_ring),
            stdout_thread: None,
            stderr_thread: None,
            read_timeout: config.read_poll_timeout,
            kill_wait_timeout: config.kill_wait_timeout,
            exit_code: None,
            exit_code_checked: false,
            stderr_exit_drained: false,
            eof: false,
            child_pid,
        };
        let stdout = source
            .child
            .as_mut()
            .and_then(|c| c.stdout.take())
            .ok_or_else(|| TransportError::SpawnFailed("stdout pipe unavailable".to_owned()))?;
        let stderr = source
            .child
            .as_mut()
            .and_then(|c| c.stderr.take())
            .ok_or_else(|| TransportError::SpawnFailed("stderr pipe unavailable".to_owned()))?;
        let max_line_bytes = config.max_line_bytes.max(1);
        let (stdout_done_tx, stdout_done_rx) = mpsc::channel();
        let stdout_handle = thread::Builder::new()
            .name("sms-transport-stdout".to_owned())
            .spawn(move || {
                let _done = DoneSignal(stdout_done_tx);
                stdout_reader(stdout, max_line_bytes, line_tx);
            })
            .map_err(|error| {
                TransportError::SpawnFailed(format!("stdout reader: {}", error.kind()))
            })?;
        source.stdout_thread = Some(ManagedThread {
            handle: stdout_handle,
            done: stdout_done_rx,
        });
        let (stderr_done_tx, stderr_done_rx) = mpsc::channel();
        let stderr_handle = thread::Builder::new()
            .name("sms-transport-stderr".to_owned())
            .spawn(move || {
                let _done = DoneSignal(stderr_done_tx);
                stderr_reader(stderr, stderr_ring);
            })
            .map_err(|error| {
                TransportError::SpawnFailed(format!("stderr reader: {}", error.kind()))
            })?;
        source.stderr_thread = Some(ManagedThread {
            handle: stderr_handle,
            done: stderr_done_rx,
        });

        Ok(source)
    }

    #[must_use]
    pub fn child_pid(&self) -> u32 {
        self.child_pid
    }

    #[must_use]
    pub fn stderr_summary(&self) -> StderrSummary {
        self.stderr
            .lock()
            .map(|ring| ring.summary())
            .unwrap_or(StderrSummary {
                total_bytes: 0,
                kept_bytes: 0,
                categories: Vec::new(),
            })
    }

    fn reap(&mut self) -> Option<i32> {
        if self.exit_code_checked {
            return self.exit_code;
        }
        if let Some(child) = self.child.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.exit_code = status.code();
                    self.exit_code_checked = true;
                }
                Ok(None) => {}
                Err(_) => {
                    self.exit_code = None;
                    self.exit_code_checked = true;
                }
            }
        } else {
            self.exit_code_checked = true;
        }
        self.exit_code
    }

    fn wait_stderr(&mut self, timeout: Duration) {
        let finished = match self.stderr_thread.as_ref() {
            Some(thread) => thread.wait_done(timeout),
            None => return,
        };
        if finished {
            if let Some(thread) = self.stderr_thread.take() {
                let _ = thread.handle.join();
            }
        }
    }

    fn drain_stderr_after_exit(&mut self) {
        if self.exit_code_checked && !self.stderr_exit_drained {
            self.stderr_exit_drained = true;
            self.wait_stderr(STDERR_DRAIN_TIMEOUT.min(self.kill_wait_timeout));
        }
    }

    fn finish_eof(&mut self) {
        self.eof = true;
        let _ = self.reap();
        self.wait_stderr(STDERR_DRAIN_TIMEOUT.min(self.kill_wait_timeout));
        if self.exit_code_checked {
            self.stderr_exit_drained = true;
        }
    }
}

fn classify_spawn_error(error: std::io::Error) -> TransportError {
    match error.kind() {
        std::io::ErrorKind::NotFound => {
            TransportError::CliMissing(format!("spawn failed: {}", error.kind()))
        }
        std::io::ErrorKind::PermissionDenied => TransportError::AccessDenied,
        _ => TransportError::SpawnFailed(format!("spawn failed: {}", error.kind())),
    }
}

fn stdout_reader(mut stdout: impl Read, max_line_bytes: usize, tx: SyncSender<LineMsg>) {
    let mut assembler = LineAssembler::new(max_line_bytes);
    let mut chunk = [0u8; 8192];
    let mut events = Vec::new();
    loop {
        match stdout.read(&mut chunk) {
            Ok(0) => {
                assembler.finish(&mut events);
                for event in events.drain(..) {
                    let message = match event {
                        AssembledLine::Line(line) => LineMsg::Line(line),
                        AssembledLine::TooLong { limit } => LineMsg::TooLong { limit },
                    };
                    if tx.send(message).is_err() {
                        return;
                    }
                }
                let _ = tx.send(LineMsg::Eof);
                break;
            }
            Ok(read) => {
                assembler.feed(&chunk[..read], &mut events);
                let mut disconnected = false;
                for event in events.drain(..) {
                    let message = match event {
                        AssembledLine::Line(line) => LineMsg::Line(line),
                        AssembledLine::TooLong { limit } => LineMsg::TooLong { limit },
                    };
                    if tx.send(message).is_err() {
                        disconnected = true;
                        break;
                    }
                }
                if disconnected {
                    break;
                }
            }
            Err(error) => {
                if tx
                    .send(LineMsg::Io(format!("stdout read failed: {}", error.kind())))
                    .is_ok()
                {
                    let _ = tx.send(LineMsg::Eof);
                }
                break;
            }
        }
    }
}

fn stderr_reader(mut stderr: impl Read, ring: Arc<Mutex<StderrRing>>) {
    let mut chunk = [0u8; 4096];
    loop {
        match stderr.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                if let Ok(mut guard) = ring.lock() {
                    guard.push(&chunk[..read]);
                }
            }
            Err(_) => break,
        }
    }
}

impl LogSource for ProcessLogSource {
    fn next_line(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        if self.eof {
            return Ok(None);
        }
        let Some(line_rx) = self.line_rx.as_ref() else {
            self.finish_eof();
            return Ok(None);
        };
        match line_rx.recv_timeout(self.read_timeout) {
            Ok(LineMsg::Line(line)) => Ok(Some(line)),
            Ok(LineMsg::TooLong { limit }) => Err(TransportError::LineTooLong { limit }),
            Ok(LineMsg::Io(message)) => Err(TransportError::Io(message)),
            Ok(LineMsg::Eof) => {
                self.finish_eof();
                Ok(None)
            }
            Err(RecvTimeoutError::Timeout) => {
                let _ = self.reap();
                Err(TransportError::ReadTimeout {
                    timeout_ms: u64::try_from(self.read_timeout.as_millis()).unwrap_or(u64::MAX),
                })
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.finish_eof();
                Ok(None)
            }
        }
    }
}

impl ManagedLogSource for ProcessLogSource {
    fn exit_code(&mut self) -> Option<i32> {
        let code = self.reap();
        self.drain_stderr_after_exit();
        code
    }

    fn error_category(&mut self) -> Option<ConnectionReason> {
        let _ = self.reap();
        self.drain_stderr_after_exit();
        self.stderr
            .lock()
            .ok()
            .and_then(|ring| ring.connection_reason())
    }

    fn stderr_summary(&self) -> Option<StderrSummary> {
        Some(self.stderr_summary())
    }
}

impl Drop for ProcessLogSource {
    fn drop(&mut self) {
        // Drop receiver first so a blocked sync_channel send wakes up immediately.
        drop(self.line_rx.take());
        let deadline = Instant::now() + self.kill_wait_timeout;
        // Close the job handle first so KILL_ON_JOB_CLOSE terminates the child
        // tree and any grandchildren still holding stdout/stderr before waiting.
        #[cfg(windows)]
        drop(self.job.take());
        // Only the exact Child created by this source is touched.
        if let Some(mut child) = self.child.take() {
            if let Some(code) = kill_and_reap(&mut child, deadline) {
                self.exit_code = code;
                self.exit_code_checked = true;
            }
        }
        if let Some(thread) = self.stdout_thread.take() {
            thread.join_bounded(deadline.saturating_duration_since(Instant::now()));
        }
        if let Some(thread) = self.stderr_thread.take() {
            thread.join_bounded(deadline.saturating_duration_since(Instant::now()));
        }
    }
}

/// Configuration for the bundled LuatOS log decoder.
#[derive(Clone, Debug)]
pub struct LuatosCliConfig {
    pub cli_path: PathBuf,
    pub port: String,
    pub baud: u32,
    /// `Some(hex)` verifies the binary before every spawn; `None` explicitly
    /// disables the check for diagnostic/test configurations only.
    pub expected_sha256: Option<String>,
    pub process: ProcessConfig,
}

impl LuatosCliConfig {
    #[must_use]
    pub fn new(cli_path: impl Into<PathBuf>, port: impl Into<String>) -> Self {
        Self {
            cli_path: cli_path.into(),
            port: port.into(),
            baud: DEFAULT_BAUD,
            expected_sha256: None,
            process: ProcessConfig::default(),
        }
    }
}

/// Exact argument vector for the verified USB log command.
#[must_use]
pub fn luatos_cli_args(port: &str, baud: u32) -> Vec<OsString> {
    vec![
        OsString::from("log"),
        OsString::from("view-binary"),
        OsString::from("--port"),
        OsString::from(port),
        OsString::from("--baud"),
        OsString::from(baud.to_string()),
        OsString::from("--probe"),
    ]
}

/// Production log source spawning the bundled `luatos-cli.exe` directly.
pub struct LuatosCliSource {
    inner: ProcessLogSource,
}

impl LuatosCliSource {
    pub fn spawn(config: &LuatosCliConfig) -> Result<Self, TransportError> {
        if !config.cli_path.is_file() {
            return Err(TransportError::CliMissing(format!(
                "CLI not found: {}",
                config.cli_path.display()
            )));
        }
        verify_file_sha256(&config.cli_path, config.expected_sha256.as_deref())?;
        let args = luatos_cli_args(&config.port, config.baud);
        let inner =
            ProcessLogSource::spawn_with_program(&config.cli_path, &args, config.process.clone())?;
        Ok(Self { inner })
    }

    #[must_use]
    pub fn child_pid(&self) -> u32 {
        self.inner.child_pid()
    }

    #[must_use]
    pub fn stderr_summary(&self) -> StderrSummary {
        self.inner.stderr_summary()
    }
}

impl LogSource for LuatosCliSource {
    fn next_line(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        self.inner.next_line()
    }
}

impl ManagedLogSource for LuatosCliSource {
    fn exit_code(&mut self) -> Option<i32> {
        self.inner.exit_code()
    }

    fn error_category(&mut self) -> Option<ConnectionReason> {
        self.inner.error_category()
    }

    fn stderr_summary(&self) -> Option<StderrSummary> {
        Some(self.inner.stderr_summary())
    }
}

/// Small helper used by writing synthetic stderr in tests.
#[allow(dead_code)]
fn unused_write_helper(mut target: impl Write, data: &[u8]) -> std::io::Result<()> {
    target.write_all(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(events: &[AssembledLine]) -> Vec<String> {
        events
            .iter()
            .map(|event| match event {
                AssembledLine::Line(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                AssembledLine::TooLong { limit } => format!("<too-long:{limit}>"),
            })
            .collect()
    }

    #[test]
    fn assembler_handles_chunk_boundaries_crlf_and_final_partial() {
        let mut assembler = LineAssembler::new(64);
        let mut out = Vec::new();
        assembler.feed(b"first\r", &mut out);
        assert!(out.is_empty());
        assembler.feed(b"\nsecond\nthird", &mut out);
        assert_eq!(lines(&out), vec!["first", "second"]);
        out.clear();
        assembler.feed(b"-tail\n", &mut out);
        assert_eq!(lines(&out), vec!["third-tail"]);
        out.clear();
        assembler.feed(b"last-without-newline", &mut out);
        assembler.finish(&mut out);
        assert_eq!(lines(&out), vec!["last-without-newline"]);
        out.clear();
        assembler.finish(&mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn assembler_caps_lines_and_resynchronises_at_next_newline() {
        let mut assembler = LineAssembler::new(8);
        let mut out = Vec::new();
        assembler.feed(b"1234567890", &mut out); // emits TooLong immediately
        assert_eq!(lines(&out), vec!["<too-long:8>"]);
        out.clear();
        assembler.feed(b"more-dropped\nok\n", &mut out);
        assert_eq!(lines(&out), vec!["ok"]);
        out.clear();
        assembler.feed(b"12345678\r\n", &mut out); // exactly max after CR strip
        assert_eq!(lines(&out), vec!["12345678"]);
        out.clear();
        assembler.feed(b"123456789", &mut out);
        assert_eq!(lines(&out), vec!["<too-long:8>"]);
        out.clear();
        assembler.feed(b"\nafter\n", &mut out);
        assert_eq!(lines(&out), vec!["after"]);
    }

    #[test]
    fn assembler_preserves_invalid_utf8_bytes() {
        let mut assembler = LineAssembler::new(16);
        let mut out = Vec::new();
        assembler.feed(&[0xff, 0xfe, b'A', b'\n'], &mut out);
        assert_eq!(out, vec![AssembledLine::Line(vec![0xff, 0xfe, b'A'])]);
    }

    #[test]
    fn stderr_ring_is_bounded_and_only_exposes_categories() {
        let mut ring = StderrRing::new(16);
        ring.push(b"prefix Access is ");
        ring.push(b"DENIED suffix that is longer than sixteen bytes");
        let summary = ring.summary();
        assert_eq!(summary.total_bytes, 64);
        assert_eq!(summary.kept_bytes, 16);
        assert_eq!(summary.categories, vec!["ACCESS_DENIED"]);
        assert_eq!(
            ring.connection_reason(),
            Some(ConnectionReason::AccessDenied)
        );

        let mut busy = StderrRing::new(32);
        busy.push("串口被占用".as_bytes());
        assert_eq!(busy.summary().categories, vec!["PORT_BUSY"]);
        assert_eq!(busy.connection_reason(), Some(ConnectionReason::PortBusy));

        let mut gbk = StderrRing::new(4);
        gbk.push(&[0xBE, 0xDC, 0xBE]);
        gbk.push(&[0xF8, 0xB7, 0xC3, 0xCE, 0xCA, 0xD5, 0xBC, 0xD3, 0xC3]);
        let gbk_summary = gbk.summary();
        assert_eq!(gbk_summary.total_bytes, 12);
        assert_eq!(gbk_summary.kept_bytes, 4);
        assert_eq!(gbk_summary.categories, vec!["ACCESS_DENIED", "PORT_BUSY"]);

        let mut zero_keep = StderrRing::new(0);
        zero_keep.push(&[0xD5, 0xFD, 0xD4, 0xDA, 0xCA, 0xB9, 0xD3, 0xC3]);
        assert_eq!(zero_keep.summary().kept_bytes, 0);
        assert_eq!(zero_keep.summary().categories, vec!["PORT_BUSY"]);
    }

    #[test]
    fn luatos_cli_args_are_exact_and_shell_free() {
        let args = luatos_cli_args("COM3", DEFAULT_BAUD);
        let rendered: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rendered,
            vec![
                "log",
                "view-binary",
                "--port",
                "COM3",
                "--baud",
                "2000000",
                "--probe"
            ]
        );
    }
}

#[cfg(all(test, windows))]
mod windows_job_tests {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::time::{SystemTime, UNIX_EPOCH};
    fn ps() -> PathBuf {
        let p = std::env::var_os("SystemRoot")
            .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        assert!(p.is_file(), "missing {}", p.display());
        p
    }
    fn b64(s: &str) -> String {
        const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let (b, mut o) = (
            s.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
            String::new(),
        );
        for c in b.chunks(3) {
            let (x, y, z) = (c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0));
            o.push(T[(x >> 2) as usize] as char);
            o.push(T[(((x & 3) << 4) | (y >> 4)) as usize] as char);
            o.push(if c.len() > 1 {
                T[(((y & 15) << 2) | (z >> 6)) as usize] as char
            } else {
                '='
            });
            o.push(if c.len() > 2 {
                T[(z & 63) as usize] as char
            } else {
                '='
            });
        }
        o
    }
    fn check(ps: &Path, ts: &[(u32, i64)], ms: u64, kill: bool) -> Result<(), String> {
        let l = ts
            .iter()
            .map(|(p, t)| format!("'{p}:{t}'"))
            .collect::<Vec<_>>()
            .join(",");
        let a = if kill {
            "Stop-Process -Id $x.Id -Force -EA SilentlyContinue"
        } else {
            "$a+=$e"
        };
        let sc = format!("$t=@({l});$d=[DateTime]::UtcNow.AddMilliseconds({ms});do{{$a=@();foreach($e in $t){{$p,$k=$e.Split(':');$x=Get-Process -Id ([int]$p) -EA SilentlyContinue;if($null -ne $x){{try{{if($x.StartTime.ToUniversalTime().Ticks -eq [int64]$k){{{a}}}}}catch{{}}}}}}if($a.Count -eq 0){{exit 0}}Start-Sleep -Milliseconds 50}}while([DateTime]::UtcNow -lt $d);[Console]::Out.WriteLine($a -join ',');exit 1");
        let out = Command::new(ps)
            .creation_flags(0x0800_0000)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand",
                &b64(&sc),
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stdout).trim().into())
        }
    }
    struct Guard(PathBuf, Vec<(u32, i64)>);
    impl Drop for Guard {
        fn drop(&mut self) {
            if !self.1.is_empty() {
                let _ = check(&self.0, &self.1, 0, true);
            }
        }
    }
    fn run(exit_early: bool) {
        let (ps, ns) = (
            ps(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        );
        let tag = format!("sj_{}_{ns}", std::process::id());
        let id = "$PID+':'+(Get-Process -Id $PID).StartTime.ToUniversalTime().Ticks";
        let gc = format!("[Console]::Error.WriteLine('E_{tag}');[Console]::Error.Flush();[Console]::Out.WriteLine('G_{tag}='+{id});[Console]::Out.Flush();Start-Sleep -Seconds 30");
        let pq = ps.to_string_lossy().replace('\'', "''");
        let tail = if exit_early {
            ""
        } else {
            ";Start-Sleep -Seconds 30"
        };
        let par = format!("$ErrorActionPreference='Stop';[Console]::Out.WriteLine('C_{tag}='+{id});[Console]::Out.Flush();$null=Start-Process -FilePath '{pq}' -ArgumentList '-NoProfile','-NonInteractive','-EncodedCommand','{}' -NoNewWindow -PassThru{tail}", b64(&gc));
        let args: Vec<OsString> = [
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
            &b64(&par),
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let mut g_res = Guard(ps.clone(), Vec::new());
        let mut src = ProcessLogSource::spawn_with_program(
            &ps,
            &args,
            ProcessConfig {
                read_poll_timeout: Duration::from_millis(250),
                kill_wait_timeout: Duration::from_secs(8),
                ..ProcessConfig::default()
            },
        )
        .expect("spawn");
        let prs = |s: &str, k: &str| -> Option<(u32, i64)> {
            let (x, y) = s.strip_prefix(k)?.split_once(':')?;
            Some((x.parse().ok()?, y.parse().ok()?))
        };
        let (mut c, mut g, dl) = (None, None, Instant::now() + Duration::from_secs(15));
        while (c.is_none() || g.is_none()) && Instant::now() < dl {
            match src.next_line() {
                Ok(Some(b)) => {
                    let s = String::from_utf8_lossy(&b);
                    if let Some(v) = prs(s.trim(), &format!("C_{tag}=")) {
                        g_res.1.push(v);
                        c = Some(v);
                    } else if let Some(v) = prs(s.trim(), &format!("G_{tag}=")) {
                        g_res.1.push(v);
                        g = Some(v);
                    }
                }
                Ok(None) => panic!("early EOF"),
                Err(TransportError::ReadTimeout { .. }) => {}
                Err(e) => panic!("{e:?}"),
            }
        }
        let (c, g) = (c.expect("child"), g.expect("grandchild"));
        assert!(c.0 == src.child_pid() && c.0 != g.0);
        let edl = Instant::now() + Duration::from_secs(2);
        while src.stderr_summary().total_bytes == 0 && Instant::now() < edl {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(src.stderr_summary().total_bytes > 0);
        if exit_early {
            let xdl = Instant::now() + Duration::from_secs(10);
            while src.exit_code().is_none() && Instant::now() < xdl {
                thread::sleep(Duration::from_millis(25));
            }
            assert_eq!(src.exit_code(), Some(0));
            assert!(matches!(
                src.next_line(),
                Err(TransportError::ReadTimeout { .. })
            ));
        }
        let pids = src.job.as_ref().expect("job").process_ids().expect("query");
        assert!(
            pids.contains(&g.0) && (exit_early || pids.contains(&c.0)),
            "{pids:?}"
        );
        let t = Instant::now();
        drop(src);
        assert!(
            t.elapsed() < Duration::from_secs(4),
            "Drop {:?}",
            t.elapsed()
        );
        check(&ps, &g_res.1, 5000, false).expect("alive after Drop");
        g_res.1.clear();
    }
    #[test]
    fn drop_kills_child_and_grandchild() {
        run(false);
    }
    #[test]
    fn drop_kills_orphaned_grandchild() {
        run(true);
    }
}
