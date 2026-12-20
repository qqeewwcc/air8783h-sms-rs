#![allow(unsafe_code)]
//! Minimal Windows named-pipe transport: local byte-stream NDJSON, single
//! pump thread per connection.
//!
//! Windows synchronous pipe handles must not have a blocking `ReadFile`
//! pending while the server wants to write. The pump therefore peeks for input
//! and drains queued outbound notifications/responses between reads.

use std::ffi::c_void;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

type Handle = *mut c_void;
const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
const PIPE_WAIT: u32 = 0x0000_0000;
const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
const PIPE_UNLIMITED_INSTANCES: u32 = 255;
const ERROR_PIPE_CONNECTED: u32 = 535;
const ERROR_PIPE_BUSY: u32 = 231;
const OUTBOUND_QUEUE_CAPACITY: usize = 512;

#[link(name = "kernel32")]
extern "system" {
    fn CreateNamedPipeW(
        name: *const u16,
        open_mode: u32,
        pipe_mode: u32,
        max_instances: u32,
        out_buffer_size: u32,
        in_buffer_size: u32,
        default_timeout: u32,
        security_attributes: *mut c_void,
    ) -> Handle;
    fn ConnectNamedPipe(handle: Handle, overlapped: *mut c_void) -> i32;
    fn PeekNamedPipe(
        pipe: Handle,
        buffer: *mut c_void,
        buffer_size: u32,
        bytes_read: *mut u32,
        total_bytes_avail: *mut u32,
        bytes_left_this_message: *mut u32,
    ) -> i32;
    fn GetLastError() -> u32;
}

fn wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Cloneable outbound line queue for one connected client.
#[derive(Clone)]
pub struct PipeWriter {
    tx: SyncSender<String>,
    closed: Arc<AtomicBool>,
}

impl PipeWriter {
    /// Queue one already-encoded NDJSON line (a trailing newline is ensured).
    pub fn send_line(&self, mut line: String) -> bool {
        if !line.ends_with('\n') {
            line.push('\n');
        }
        if line.len() > sms_core::MAX_IPC_FRAME_BYTES + 1 {
            self.closed.store(true, Ordering::Relaxed);
            return false;
        }
        match self.tx.try_send(line) {
            Ok(()) => true,
            Err(_) => {
                self.closed.store(true, Ordering::Relaxed);
                false
            }
        }
    }
}

/// One connection. The same thread reads requests and writes responses/events.
pub struct PipeConnection {
    pub writer: PipeWriter,
    rx: Receiver<String>,
    file: File,
    pending: Vec<u8>,
    eof: bool,
}

impl PipeConnection {
    /// Flush queued responses before closing a connection.
    pub fn flush(&mut self) -> io::Result<()> {
        self.flush_outbound()
    }

    fn flush_outbound(&mut self) -> io::Result<()> {
        if self.writer.closed.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "outbound queue overflowed or peer closed",
            ));
        }
        loop {
            match self.rx.try_recv() {
                Ok(line) => {
                    self.file.write_all(line.as_bytes())?;
                    self.file.flush()?;
                }
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
    }

    /// Wait up to `timeout` for one complete NDJSON frame while continuing to
    /// flush outbound events/responses. `Ok(None)` means the peer closed.
    pub fn next_frame(&mut self, timeout: Duration) -> io::Result<Option<Vec<u8>>> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            self.flush_outbound()?;
            if self.eof {
                if let Some(position) = self.pending.iter().position(|byte| *byte == b'\n') {
                    let mut line: Vec<u8> = self.pending.drain(..=position).collect();
                    line.pop();
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    return Ok(Some(line));
                }
                if !self.pending.is_empty() {
                    return Ok(Some(std::mem::take(&mut self.pending)));
                }
                return Ok(None);
            }
            let mut available: u32 = 0;
            let ok = unsafe {
                PeekNamedPipe(
                    self.file.as_raw_handle() as Handle,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &mut available,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                self.eof = true;
                continue;
            }
            if available > 0 {
                let mut buffer = [0u8; 8192];
                let want = (available as usize).min(buffer.len());
                let read = self.file.read(&mut buffer[..want])?;
                if read == 0 {
                    self.eof = true;
                    continue;
                }
                self.pending.extend_from_slice(&buffer[..read]);
                if let Some(position) = self.pending.iter().position(|byte| *byte == b'\n') {
                    if position > sms_core::MAX_IPC_FRAME_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "IPC frame too large",
                        ));
                    }
                    let mut line: Vec<u8> = self.pending.drain(..=position).collect();
                    line.pop();
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    return Ok(Some(line));
                }
                if self.pending.len() > sms_core::MAX_IPC_FRAME_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "IPC frame too large",
                    ));
                }
                continue;
            }
            if std::time::Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "IPC connection idle timeout",
                ));
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

/// Accept named-pipe clients forever. Each connection runs `on_connect` in its
/// own thread and uses one single-threaded pump for both directions.
pub fn serve<F>(pipe_name: &str, on_connect: F) -> io::Result<()>
where
    F: Fn(PipeConnection) + Send + Sync + 'static,
{
    let name = wide_null(pipe_name);
    let on_connect = std::sync::Arc::new(on_connect);
    let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    loop {
        let handle = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                pipe_mode,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let connected = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) };
        if connected == 0 {
            let code = unsafe { GetLastError() };
            if code != ERROR_PIPE_CONNECTED {
                let _ = unsafe { File::from_raw_handle(handle as RawHandle) };
                if code == ERROR_PIPE_BUSY {
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
                return Err(io::Error::from_raw_os_error(code as i32));
            }
        }
        let file = unsafe { File::from_raw_handle(handle as RawHandle) };
        let (tx, rx) = mpsc::sync_channel::<String>(OUTBOUND_QUEUE_CAPACITY);
        let connection = PipeConnection {
            writer: PipeWriter {
                tx,
                closed: Arc::new(AtomicBool::new(false)),
            },
            rx,
            file,
            pending: Vec::new(),
            eof: false,
        };
        let callback = std::sync::Arc::clone(&on_connect);
        thread::Builder::new()
            .name("smsd-ipc-client".to_owned())
            .spawn(move || callback(connection))
            .map_err(|error| io::Error::other(error.to_string()))?;
    }
}
