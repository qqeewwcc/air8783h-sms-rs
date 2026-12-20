//! Thin named-pipe client and reconnect loop for the Rust receive daemon.

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter};

#[link(name = "kernel32")]
extern "system" {
    fn PeekNamedPipe(
        pipe: *mut c_void,
        buffer: *mut c_void,
        buffer_size: u32,
        bytes_read: *mut u32,
        total_bytes_avail: *mut u32,
        bytes_left_this_message: *mut u32,
    ) -> i32;
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcFailure {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

impl RpcFailure {
    pub fn unavailable(message: &str) -> Self {
        Self {
            code: "DAEMON_UNAVAILABLE".to_owned(),
            message: message.to_owned(),
            retryable: true,
        }
    }
}

type PendingResult = Result<Value, RpcFailure>;

#[derive(Debug, PartialEq, Eq)]
struct OutboundFrame {
    generation: u64,
    line: String,
}

struct ActiveConnection {
    generation: u64,
    tx: mpsc::Sender<OutboundFrame>,
}

struct PendingEntry {
    generation: u64,
    sender: mpsc::Sender<PendingResult>,
}

#[derive(Default)]
struct TransportState {
    latest_generation: u64,
    active: Option<ActiveConnection>,
    pending: HashMap<String, PendingEntry>,
}

impl TransportState {
    fn begin_connection(&mut self) -> u64 {
        self.latest_generation += 1;
        self.latest_generation
    }

    fn activate(&mut self, generation: u64, tx: mpsc::Sender<OutboundFrame>) -> bool {
        if generation != self.latest_generation {
            return false;
        }
        self.active = Some(ActiveConnection { generation, tx });
        true
    }

    fn send_request(
        &mut self,
        id: String,
        line: String,
        result_tx: mpsc::Sender<PendingResult>,
    ) -> Result<u64, RpcFailure> {
        let generation = self
            .active
            .as_ref()
            .ok_or_else(|| RpcFailure::unavailable("Rust 后台服务尚未连接"))?
            .generation;
        self.send_for_generation(generation, id, line, result_tx)?;
        Ok(generation)
    }

    fn send_for_generation(
        &mut self,
        expected_generation: u64,
        id: String,
        line: String,
        result_tx: mpsc::Sender<PendingResult>,
    ) -> Result<(), RpcFailure> {
        let Some(active) = self.active.as_ref() else {
            return Err(RpcFailure::unavailable("Rust 后台服务尚未连接"));
        };
        if active.generation != expected_generation {
            return Err(RpcFailure::unavailable("后台连接已切换"));
        }
        let frame = OutboundFrame {
            generation: active.generation,
            line,
        };
        if active.tx.send(frame).is_err() {
            self.active = None;
            return Err(RpcFailure::unavailable("后台连接已断开"));
        }
        self.pending.insert(
            id,
            PendingEntry {
                generation: expected_generation,
                sender: result_tx,
            },
        );
        Ok(())
    }

    fn take_pending(&mut self, generation: u64, id: &str) -> Option<mpsc::Sender<PendingResult>> {
        match self.pending.get(id) {
            Some(entry) if entry.generation == generation => {
                self.pending.remove(id).map(|entry| entry.sender)
            }
            _ => None,
        }
    }

    fn disconnect_generation(
        &mut self,
        generation: u64,
    ) -> (bool, Vec<mpsc::Sender<PendingResult>>) {
        if matches!(self.active.as_ref(), Some(conn) if conn.generation == generation) {
            self.active = None;
        }
        let mut remaining = HashMap::new();
        let mut failed = Vec::new();
        for (id, entry) in self.pending.drain() {
            if entry.generation == generation {
                failed.push(entry.sender);
            } else {
                remaining.insert(id, entry);
            }
        }
        self.pending = remaining;
        (generation == self.latest_generation, failed)
    }
}

pub struct Daemon {
    app: AppHandle,
    transport: Mutex<TransportState>,
    next_id: AtomicU64,
    close_action: Mutex<String>,
}

impl Daemon {
    fn trace(&self, message: &str) {
        use std::io::Write;
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let Some(dir) = exe.parent().map(|p| p.join("logs")) else {
            return;
        };
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("transport.log"))
        {
            let _ = writeln!(file, "{message}");
        }
    }

    pub fn start(app: AppHandle) -> Arc<Self> {
        let daemon = Arc::new(Self {
            app,
            transport: Mutex::new(TransportState::default()),
            next_id: AtomicU64::new(1),
            close_action: Mutex::new(String::new()),
        });
        let worker = Arc::clone(&daemon);
        thread::Builder::new()
            .name("air8783h-pipe-client".to_owned())
            .spawn(move || worker.run_connection_loop())
            .expect("start daemon pipe client");
        daemon
    }

    pub fn close_action(&self) -> String {
        self.close_action
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value, RpcFailure> {
        let sequence = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("ui-{}-{sequence}", std::process::id());
        let payload = json!({"v": 1, "id": id, "method": method, "params": params});
        let mut line = serde_json::to_string(&payload).map_err(|_| RpcFailure {
            code: "BRIDGE_ERROR".to_owned(),
            message: "请求编码失败".to_owned(),
            retryable: false,
        })?;
        line.push('\n');
        let (result_tx, result_rx) = mpsc::channel();
        let generation = match self
            .transport
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .send_request(id.clone(), line, result_tx)
        {
            Ok(generation) => generation,
            Err(error) => {
                self.trace(&format!("call {method} send failed code={}", error.code));
                return Err(error);
            }
        };
        match result_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(result) => {
                self.trace(&format!(
                    "call {method} reply ok={} code={}",
                    result.is_ok(),
                    result
                        .as_ref()
                        .err()
                        .map(|e| e.code.as_str())
                        .unwrap_or("-")
                ));
                result
            }
            Err(_) => {
                self.trace(&format!("call {method} timeout generation={generation}"));
                let _ = self
                    .transport
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take_pending(generation, &id);
                Err(RpcFailure {
                    code: "DAEMON_UNAVAILABLE".to_owned(),
                    message: "后台响应超时".to_owned(),
                    retryable: true,
                })
            }
        }
    }

    fn emit_transport(&self, connected: bool, error: Option<RpcFailure>) {
        self.trace(&format!(
            "emit connected={connected} error={}",
            error.as_ref().map(|e| e.code.as_str()).unwrap_or("-")
        ));
        let _ = self.app.emit(
            "daemon-transport",
            json!({"connected": connected, "error": error}),
        );
    }

    fn fail_pending(&self, generation: u64, error: &RpcFailure) -> bool {
        let (is_current, senders) = self
            .transport
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .disconnect_generation(generation);
        for sender in senders {
            let _ = sender.send(Err(error.clone()));
        }
        is_current
    }

    fn observe_preferences(&self, value: &Value) {
        if let Some(action) = value
            .get("preferences")
            .and_then(|prefs| prefs.get("closeAction"))
            .and_then(Value::as_str)
            .or_else(|| value.get("closeAction").and_then(Value::as_str))
        {
            if let Ok(mut current) = self.close_action.lock() {
                *current = action.to_owned();
            }
        }
    }

    fn handle_server_line(
        &self,
        generation: u64,
        line: &str,
        hello_seen: &mut bool,
    ) -> Result<(), RpcFailure> {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return Ok(());
        };
        if let Some(id) = value.get("id").and_then(Value::as_str) {
            if id == "__hello__" {
                if value.get("ok").and_then(Value::as_bool) == Some(true) {
                    *hello_seen = true;
                    return Ok(());
                }
                let error = value.get("error").cloned().unwrap_or(Value::Null);
                return Err(RpcFailure {
                    code: error
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("PROTOCOL_INCOMPATIBLE")
                        .to_owned(),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("后台握手被拒绝")
                        .to_owned(),
                    retryable: error
                        .get("retryable")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                });
            }
            let outcome = if value.get("ok").and_then(Value::as_bool) == Some(true) {
                let result = value.get("result").cloned().unwrap_or(Value::Null);
                if let Some(prefs) = result.get("preferences") {
                    self.observe_preferences(prefs);
                }
                if let Some(action) = result.get("closeAction").and_then(Value::as_str) {
                    if let Ok(mut current) = self.close_action.lock() {
                        *current = action.to_owned();
                    }
                }
                Ok(result)
            } else {
                let error = value.get("error").cloned().unwrap_or(Value::Null);
                Err(RpcFailure {
                    code: error
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("RPC_ERROR")
                        .to_owned(),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("后台请求失败")
                        .to_owned(),
                    retryable: error
                        .get("retryable")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                })
            };
            let sender = self
                .transport
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take_pending(generation, id);
            self.trace(&format!(
                "reply id={id} generation={generation} matched={}",
                sender.is_some()
            ));
            if let Some(sender) = sender {
                let _ = sender.send(outcome);
            }
            return Ok(());
        }
        if let Some(event) = value.get("event").and_then(Value::as_str) {
            self.trace(&format!("event={event} generation={generation}"));
            if event == "settings.updated" {
                if let Some(data) = value.get("data") {
                    self.observe_preferences(data);
                }
            }
            let _ = self.app.emit("daemon-event", value);
        }
        Ok(())
    }

    fn run_connection_loop(self: Arc<Self>) {
        let mut backoff_ms = 400u64;
        let mut first_failure = true;
        loop {
            let name = pipe_name();
            let file = match OpenOptions::new().read(true).write(true).open(&name) {
                Ok(file) => file,
                Err(_) => {
                    if first_failure {
                        self.emit_transport(
                            false,
                            Some(RpcFailure::unavailable("后台服务未启动或管道不可达")),
                        );
                        first_failure = false;
                    }
                    thread::sleep(Duration::from_millis(backoff_ms));
                    backoff_ms = (backoff_ms * 2).min(3000);
                    continue;
                }
            };
            backoff_ms = 400;
            first_failure = true;
            let generation = self
                .transport
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .begin_connection();
            let (tx, rx) = mpsc::channel::<OutboundFrame>();
            self.trace(&format!("pipe open generation={generation}"));
            let mut handshake_error: Option<RpcFailure> = None;
            let hello = json!({
                "v": 1,
                "id": "__hello__",
                "method": "system.hello",
                "params": {
                    "protocolMin": 1,
                    "protocolMax": 1,
                    "clientKind": "tauri",
                    "clientVersion": env!("CARGO_PKG_VERSION")
                }
            });
            let mut hello_line = hello.to_string();
            hello_line.push('\n');
            let mut hello_ok = false;
            if !write_line(&file, &hello_line) {
                let _ = self.fail_pending(generation, &RpcFailure::unavailable("无法写入后台管道"));
                thread::sleep(Duration::from_millis(backoff_ms));
                continue;
            }
            let mut input = Vec::new();
            let mut disconnect_reason = "后台管道已断开".to_owned();
            loop {
                let mut wrote_any = false;
                loop {
                    match rx.try_recv() {
                        Ok(frame) => {
                            if frame.generation != generation {
                                continue;
                            }
                            wrote_any = true;
                            if !write_line(&file, &frame.line) {
                                disconnect_reason = "写入后台管道失败".to_owned();
                                break;
                            }
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => break,
                    }
                }
                if disconnect_reason == "写入后台管道失败" {
                    break;
                }
                let mut available: u32 = 0;
                let ok = unsafe {
                    PeekNamedPipe(
                        file.as_raw_handle(),
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        &mut available,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    break;
                }
                if available > 0 {
                    let mut buffer = [0u8; 8192];
                    let want = (available as usize).min(buffer.len());
                    let mut borrow = &file;
                    match borrow.read(&mut buffer[..want]) {
                        Ok(0) => break,
                        Ok(read) => {
                            input.extend_from_slice(&buffer[..read]);
                            let mut stop_stream = false;
                            while let Some(pos) = input.iter().position(|b| *b == b'\n') {
                                let mut line: Vec<u8> = input.drain(..=pos).collect();
                                line.pop();
                                if line.last() == Some(&b'\r') {
                                    line.pop();
                                }
                                let Ok(text) = std::str::from_utf8(&line) else {
                                    disconnect_reason = "后台帧不是有效 UTF-8".to_owned();
                                    stop_stream = true;
                                    break;
                                };
                                let text = text.trim();
                                if text.is_empty() {
                                    continue;
                                }
                                let was_hello = !hello_ok;
                                if let Err(error) =
                                    self.handle_server_line(generation, text, &mut hello_ok)
                                {
                                    handshake_error = Some(error);
                                    stop_stream = true;
                                    break;
                                }
                                if was_hello && hello_ok {
                                    let activated = self
                                        .transport
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .activate(generation, tx.clone());
                                    if !activated {
                                        disconnect_reason = "后台连接代次已过期".to_owned();
                                        stop_stream = true;
                                        break;
                                    }
                                    self.emit_transport(true, None);
                                    self.trace(&format!(
                                        "handshake activated generation={generation}"
                                    ));
                                }
                            }
                            if stop_stream {
                                break;
                            }
                            if input.len() > 2 * 1024 * 1024 {
                                disconnect_reason = "后台帧超出限制".to_owned();
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                    continue;
                }
                if !wrote_any {
                    thread::sleep(Duration::from_millis(10));
                }
            }
            let error =
                handshake_error.unwrap_or_else(|| RpcFailure::unavailable(&disconnect_reason));
            self.trace(&format!(
                "connection ended generation={generation} code={} retryable={} reason={disconnect_reason}",
                error.code, error.retryable
            ));
            if self.fail_pending(generation, &error) {
                self.emit_transport(false, Some(error.clone()));
            }
            if !error.retryable {
                return;
            }
            thread::sleep(Duration::from_millis(backoff_ms));
        }
    }
}

fn write_line(file: &File, line: &str) -> bool {
    let mut borrow = file;
    borrow.write_all(line.as_bytes()).is_ok() && borrow.flush().is_ok()
}

pub fn pipe_name() -> String {
    if let Ok(name) = std::env::var("AIR8783H_SMSD_PIPE") {
        if !name.trim().is_empty() {
            return name;
        }
    }
    let identity = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(domain), Ok(user)) if !domain.is_empty() && !user.is_empty() => {
            format!("{domain}\\{user}")
        }
        _ => std::env::var("USERPROFILE").unwrap_or_else(|_| "local-user".to_owned()),
    };
    let digest = Sha256::digest(identity.as_bytes());
    let hex: String = digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!(r"\\.\pipe\air8783h-smsd-v1-{hex}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_connection_fails_without_pending() {
        let mut state = TransportState::default();
        let (tx, _rx) = mpsc::channel();
        let err = state
            .send_request("ui-1".to_owned(), "{}\n".to_owned(), tx)
            .unwrap_err();
        assert_eq!(err.code, "DAEMON_UNAVAILABLE");
        assert!(state.pending.is_empty());
    }

    #[test]
    fn send_success_routes_by_generation_and_id() {
        let mut state = TransportState::default();
        let (out_tx, out_rx) = mpsc::channel();
        let gen1 = state.begin_connection();
        assert!(state.activate(gen1, out_tx));
        let (res_tx, res_rx) = mpsc::channel();
        let sent_gen = state
            .send_request("ui-1".to_owned(), "{\"id\":\"ui-1\"}\n".to_owned(), res_tx)
            .unwrap();
        assert_eq!(sent_gen, gen1);
        let frame = out_rx.try_recv().unwrap();
        assert_eq!(frame.generation, gen1);
        assert_eq!(frame.line, "{\"id\":\"ui-1\"}\n");
        assert!(state.take_pending(gen1 + 1, "ui-1").is_none());
        let sender = state.take_pending(gen1, "ui-1").unwrap();
        sender.send(Ok(json!({"ok": true}))).unwrap();
        assert_eq!(res_rx.try_recv().unwrap().unwrap(), json!({"ok": true}));
        assert!(state.pending.is_empty());
    }

    #[test]
    fn disconnect_race_cleans_only_matching_generation() {
        let mut state = TransportState::default();
        let (out_tx1, out_rx1) = mpsc::channel();
        let gen1 = state.begin_connection();
        assert!(state.activate(gen1, out_tx1));
        let (res_tx1, res_rx1) = mpsc::channel();
        state
            .send_request("ui-1".to_owned(), "1\n".to_owned(), res_tx1)
            .unwrap();

        let (out_tx2, out_rx2) = mpsc::channel();
        let gen2 = state.begin_connection();
        assert!(state.activate(gen2, out_tx2));
        let (res_tx2, res_rx2) = mpsc::channel();
        state
            .send_request("ui-2".to_owned(), "2\n".to_owned(), res_tx2)
            .unwrap();

        let (is_current, failed) = state.disconnect_generation(gen1);
        assert!(!is_current);
        assert_eq!(failed.len(), 1);
        let err = RpcFailure::unavailable("gen1 down");
        for sender in failed {
            let _ = sender.send(Err(err.clone()));
        }
        assert_eq!(
            res_rx1.try_recv().unwrap().unwrap_err().message,
            "gen1 down"
        );
        assert!(matches!(res_rx2.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert_eq!(out_rx1.try_recv().unwrap().line, "1\n");
        assert!(matches!(
            out_rx1.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));

        let (res_tx3, _res_rx3) = mpsc::channel();
        assert_eq!(
            state
                .send_request("ui-3".to_owned(), "3\n".to_owned(), res_tx3)
                .unwrap(),
            gen2
        );
        assert_eq!(out_rx2.try_recv().unwrap().line, "2\n");
        assert_eq!(out_rx2.try_recv().unwrap().line, "3\n");

        let (is_current2, failed2) = state.disconnect_generation(gen2);
        assert!(is_current2);
        assert_eq!(failed2.len(), 2);
        assert!(state.active.is_none());
        assert!(state.pending.is_empty());
    }

    #[test]
    fn stale_generation_cannot_activate_or_send() {
        let mut state = TransportState::default();
        let (out_tx1, out_rx1) = mpsc::channel();
        let gen1 = state.begin_connection();
        assert!(state.activate(gen1, out_tx1.clone()));
        let (out_tx2, out_rx2) = mpsc::channel();
        let gen2 = state.begin_connection();
        assert!(!state.activate(gen1, out_tx1));
        assert!(state.activate(gen2, out_tx2));

        let (res_tx, _res_rx) = mpsc::channel();
        let err = state
            .send_for_generation(gen1, "ui-stale".to_owned(), "{}\n".to_owned(), res_tx)
            .unwrap_err();
        assert_eq!(err.code, "DAEMON_UNAVAILABLE");
        assert!(matches!(
            out_rx1.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        assert!(matches!(out_rx2.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert!(state.pending.is_empty());

        drop(out_rx2);
        let (dead_tx, _dead_rx) = mpsc::channel();
        let err = state
            .send_request("ui-dead".to_owned(), "{}\n".to_owned(), dead_tx)
            .unwrap_err();
        assert_eq!(err.code, "DAEMON_UNAVAILABLE");
        assert!(state.active.is_none());
        assert!(state.pending.is_empty());
    }
}
