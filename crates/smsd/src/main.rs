#![deny(unsafe_op_in_unsafe_fn)]
//! Air8783H receive daemon. G0 is deliberately receive-only: no broker client,
//! no modem write channel, and no real SMS transmission code is linked here.

mod g1_runtime;
mod pipe;

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sms_core::*;
use sms_storage::{
    LegacyImportOptions, LegacyImportOutcome, PartTransition, PartsTransition, RedbStore,
};
use sms_transport::{
    select_port, sha256_hex, DeviceDiscovery, LogSource, LuatosCliConfig, LuatosCliSource,
    ManagedLogSource, PortSelection, ProcessConfig, TransportError, WindowsDeviceDiscovery,
    BUNDLED_LUATOS_CLI_SHA256,
};

const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");
static ID_COUNTER: AtomicU64 = AtomicU64::new(1);

struct State {
    store: RedbStore,
    revision: u64,
    connection: ConnectionSnapshot,
    subscribers: Vec<pipe::PipeWriter>,
}

struct Shared {
    state: Mutex<State>,
    g1: Option<Mutex<g1_runtime::G1Runtime>>,
    instance_id: String,
    shutdown: AtomicBool,
    home: PathBuf,
}

fn now_dt() -> chrono::DateTime<chrono::Utc> {
    utc_from_ms(SystemClock.now_unix_ms()).unwrap_or_default()
}

fn new_public_id() -> String {
    let serial = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(
        "msg-{}-{:x}-{:x}",
        std::process::id(),
        SystemClock.now_unix_ms() as u64,
        serial
    )
}

fn safe_log(home: &Path, message: &str) {
    let dir = home.join("logs");
    let _ = fs::create_dir_all(&dir);
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("smsd.log"))
    {
        let stamp = now_dt().format("%Y-%m-%dT%H:%M:%SZ");
        let _ = writeln!(file, "{stamp} {message}");
    }
}

fn publish_locked(state: &mut State, event: DaemonEvent) {
    state.revision = state.revision.saturating_add(1);
    let notification = ServerNotification::new(state.revision, event);
    let Ok(mut line) = serde_json::to_string(&notification) else {
        return;
    };
    line.push('\n');
    state
        .subscribers
        .retain(|writer| writer.send_line(line.clone()));
}

fn mutate_connection<F>(shared: &Shared, change: F)
where
    F: FnOnce(&mut ConnectionSnapshot),
{
    let mut state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
    let previous = state.connection.clone();
    let mut next = previous.clone();
    change(&mut next);
    if previous.state != next.state {
        next.since = Some(now_dt());
    }
    if next == previous {
        return;
    }
    state.connection = next.clone();
    publish_locked(&mut state, DaemonEvent::ConnectionChanged(next));
}

fn set_connecting(shared: &Shared, port: &str) {
    mutate_connection(shared, |c| {
        c.state = ConnectionState::Connecting;
        c.reason = None;
        c.port = Some(port.to_owned());
        c.last_error = None;
        c.firmware_version = None;
        c.last_valid_at = None;
    });
}

fn set_disconnected(
    shared: &Shared,
    state: ConnectionState,
    reason: ConnectionReason,
    message: &str,
) {
    mutate_connection(shared, |c| {
        c.state = state;
        c.reason = Some(reason);
        c.last_error = Some(message.to_owned());
    });
}

fn mark_heartbeat(shared: &Shared, firmware_version: Option<String>) {
    mutate_connection(shared, |c| {
        // A firmware-reported fault requires a fresh daemon/device session;
        // stray alive frames must not silently erase the fault explanation.
        if c.state == ConnectionState::Fault {
            return;
        }
        c.state = ConnectionState::Online;
        c.reason = None;
        c.last_error = None;
        c.last_valid_at = Some(now_dt());
        if let Some(version) = firmware_version {
            c.firmware_version = Some(version);
        }
    });
}

fn build_snapshot(shared: &Shared, state: &State) -> Result<AppSnapshot, String> {
    let stored = state
        .store
        .snapshot()
        .map_err(|_| "storage snapshot failed".to_owned())?;
    Ok(AppSnapshot {
        schema_version: stored.schema_version,
        protocol: PROTOCOL_VERSION,
        revision: state.revision,
        instance_id: shared.instance_id.clone(),
        daemon_version: DAEMON_VERSION.to_owned(),
        server_time: now_dt(),
        connection: state.connection.clone(),
        capabilities: shared
            .g1
            .as_ref()
            .map(|runtime| {
                runtime
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .capabilities()
            })
            .unwrap_or_else(Capabilities::receive_only),
        send: SendState {
            max_unicode_scalars: MAX_SEND_UNICODE_SCALARS,
            notice_version: SEND_NOTICE_VERSION,
            pending_job_ids: stored.pending_job_ids,
        },
        stats: stored.stats,
        preferences: stored.preferences,
        conversations: stored.conversations,
    })
}

fn rpc_error(code: RpcErrorCode, message: impl Into<String>) -> RpcError {
    RpcError::new(code, message, false)
}

fn storage_error(error: sms_storage::StorageError) -> RpcError {
    match error {
        sms_storage::StorageError::InvalidInput(_) => {
            rpc_error(RpcErrorCode::InvalidArgument, "请求参数无效")
        }
        sms_storage::StorageError::RequestConflict => {
            rpc_error(RpcErrorCode::RequestIdConflict, "请求标识冲突")
        }
        _ => rpc_error(RpcErrorCode::Internal, "存储操作失败"),
    }
}

fn g1_error(error: g1_runtime::G1RuntimeError) -> RpcError {
    use g1_runtime::G1RuntimeError as E;
    match error {
        E::Unavailable => RpcError::send_unavailable_firmware(),
        E::InvalidRequest => rpc_error(
            RpcErrorCode::InvalidArgument,
            "当前原型仅支持单条短 ASCII 英文短信",
        ),
        E::NotFound => rpc_error(RpcErrorCode::NotFound, "报价不存在或已使用，请重新获取报价"),
        E::Expired => rpc_error(RpcErrorCode::QuoteExpired, "报价已过期，请重新获取报价"),
        E::Mismatch => rpc_error(
            RpcErrorCode::QuoteMismatch,
            "收件人、正文或报价信息已变化，请重新获取报价",
        ),
        E::ConfirmationRequired => rpc_error(
            RpcErrorCode::ConfirmationRequired,
            "需要明确确认费用后才能发送",
        ),
        E::Transport => RpcError::new(
            RpcErrorCode::Internal,
            "本地发送通道结果未知，请勿重复发送",
            true,
        ),
    }
}

fn set_all_g1_parts(
    shared: &Shared,
    request_id: &RequestId,
    expected_job: JobStatus,
    next_job: JobStatus,
    expected_parts: &[PartStatus],
    next_part: PartStatus,
    error_code: Option<String>,
) -> Result<JobView, sms_storage::StorageError> {
    let part_count = {
        let state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .store
            .get_job(request_id)?
            .map(|job| job.quoted_parts)
            .unwrap_or(0)
    };
    let parts = (1..=part_count)
        .map(|part_no| PartTransition {
            part_no,
            expected: expected_parts.to_vec(),
            next: next_part,
            device_msg_ref: None,
            error_code: error_code.clone(),
        })
        .collect();
    let mut state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
    let updated = state.store.transition_outbound_parts(PartsTransition {
        request_id: request_id.clone(),
        expected_job: vec![expected_job],
        next_job,
        error_code,
        parts,
    })?;
    publish_locked(&mut state, DaemonEvent::SendUpdated(updated.clone()));
    Ok(updated)
}

fn apply_g1_progress(
    shared: &Shared,
    request_id: &RequestId,
    outcome: &sms_transport::g1_job::G1ProgressOutcome,
) -> Result<Option<JobView>, sms_storage::StorageError> {
    let mut state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
    let Some(job) = state.store.get_job(request_id)? else {
        return Ok(None);
    };
    if job.status.is_conclusive() {
        return Ok(None);
    }
    let mut changes = Vec::new();
    for target in &outcome.parts {
        let Some(current) = job.parts.iter().find(|p| p.part_no == target.part_no) else {
            continue;
        };
        if current.status == target.status
            && (target.device_msg_ref.is_none() || current.device_msg_ref == target.device_msg_ref)
            && (target.error_code.is_none() || current.error_code == target.error_code)
        {
            continue;
        }
        changes.push(PartTransition {
            part_no: target.part_no,
            expected: vec![current.status],
            next: target.status,
            device_msg_ref: target.device_msg_ref,
            error_code: target.error_code.clone(),
        });
    }
    if changes.is_empty() && outcome.job_status == job.status {
        return Ok(None);
    }
    let updated = state.store.transition_outbound_parts(PartsTransition {
        request_id: request_id.clone(),
        expected_job: vec![job.status],
        next_job: outcome.job_status,
        error_code: outcome.error_code.clone(),
        parts: changes,
    })?;
    publish_locked(&mut state, DaemonEvent::SendUpdated(updated.clone()));
    Ok(Some(updated))
}

fn send_response(writer: &pipe::PipeWriter, response: RpcResponse) {
    if let Ok(line) = serde_json::to_string(&response) {
        if !writer.send_line(line) {
            eprintln!("smsd: IPC response queue closed");
        }
    } else {
        eprintln!("smsd: IPC response serialization failed");
    }
}

fn parse_params<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params)
        .map_err(|_| rpc_error(RpcErrorCode::InvalidArgument, "请求参数无效"))
}

fn dispatch(
    shared: &Arc<Shared>,
    writer: &pipe::PipeWriter,
    id: RequestId,
    method: &str,
    params: Value,
) -> Option<RpcResponse> {
    let success = |value: Value| Some(RpcResponse::success(id.clone(), value));
    let failure = |error: RpcError| Some(RpcResponse::failure(id.clone(), error));

    match method {
        methods::SNAPSHOT_GET => {
            // Register the subscriber and queue the snapshot response while
            // holding the state lock. Any later event is ordered after it.
            let mut state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            let snapshot = match build_snapshot(shared, &state) {
                Ok(value) => value,
                Err(message) => return failure(rpc_error(RpcErrorCode::Internal, message)),
            };
            let value = serde_json::to_value(snapshot).unwrap_or(Value::Null);
            state.subscribers.push(writer.clone());
            send_response(writer, RpcResponse::success(id.clone(), value));
            None
        }
        methods::MESSAGES_LIST => {
            let params: MessagesListParams = match parse_params(params) {
                Ok(v) => v,
                Err(e) => return failure(e),
            };
            let limit = match params.resolved_limit() {
                Ok(value) => value,
                Err(error) => return failure(error),
            };
            let before = match params
                .before_id
                .as_deref()
                .map(str::parse::<i64>)
                .transpose()
            {
                Ok(value) => value,
                Err(_) => {
                    return failure(rpc_error(RpcErrorCode::InvalidArgument, "beforeId 无效"))
                }
            };
            let state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            match state.store.messages_list(&params.peer, before, Some(limit)) {
                Ok(result) => success(serde_json::to_value(result).unwrap_or(Value::Null)),
                Err(error) => failure(storage_error(error)),
            }
        }
        methods::CONVERSATION_MARK_READ => {
            let params: ConversationMarkReadParams = match parse_params(params) {
                Ok(v) => v,
                Err(e) => return failure(e),
            };
            let mut state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            let through = match params.through_id.as_deref() {
                None => None,
                Some(raw) => match state.store.seq_for_public_id(raw) {
                    Ok(Some(seq)) => match i64::try_from(seq) {
                        Ok(seq) => Some(seq),
                        Err(_) => {
                            return failure(rpc_error(
                                RpcErrorCode::InvalidArgument,
                                "throughId 无效",
                            ))
                        }
                    },
                    Ok(None) => match raw.parse::<i64>() {
                        // Backward compatibility for callers passing the row sequence.
                        Ok(seq) => Some(seq),
                        Err(_) => {
                            return failure(rpc_error(
                                RpcErrorCode::InvalidArgument,
                                "throughId 无效",
                            ))
                        }
                    },
                    Err(error) => return failure(storage_error(error)),
                },
            };
            let request = MarkReadRequest {
                peer: params.peer,
                through_seq: through,
            };
            match state.store.mark_read(request) {
                Ok(result) => {
                    if result.changed {
                        if let Ok(Some(conversation)) = state.store.conversation(&result.peer) {
                            publish_locked(
                                &mut state,
                                DaemonEvent::ConversationUpdated(conversation),
                            );
                        }
                    }
                    success(serde_json::to_value(result).unwrap_or(Value::Null))
                }
                Err(error) => failure(storage_error(error)),
            }
        }
        methods::CONVERSATIONS_SEARCH => {
            let params: ConversationsSearchParams = match parse_params(params) {
                Ok(v) => v,
                Err(e) => return failure(e),
            };
            if let Err(error) = params.resolved_limit() {
                return failure(error);
            }
            let state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            match state.store.search_conversations_params(&params) {
                Ok(result) => success(serde_json::to_value(result).unwrap_or(Value::Null)),
                Err(error) => failure(storage_error(error)),
            }
        }
        methods::SETTINGS_UPDATE => {
            let params: SettingsUpdateParams = match parse_params(params) {
                Ok(v) => v,
                Err(e) => return failure(e),
            };
            let mut state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            match state.store.update_preferences(&params.patch) {
                Ok(preferences) => {
                    publish_locked(
                        &mut state,
                        DaemonEvent::SettingsUpdated(preferences.clone()),
                    );
                    success(serde_json::to_value(preferences).unwrap_or(Value::Null))
                }
                Err(error) => failure(storage_error(error)),
            }
        }
        methods::SEND_QUOTE => {
            let params: SendQuoteParams = match parse_params(params) {
                Ok(value) => value,
                Err(error) => return failure(error),
            };
            let Some(runtime) = shared.g1.as_ref() else {
                return failure(RpcError::send_unavailable_firmware());
            };
            let mut runtime = runtime.lock().unwrap_or_else(|p| p.into_inner());
            match runtime.create_quote(&params.peer, &params.body, SystemClock.now_unix_ms()) {
                Ok(result) => success(serde_json::to_value(result).unwrap_or(Value::Null)),
                Err(error) => failure(g1_error(error)),
            }
        }
        methods::SEND_SUBMIT => {
            let params: SendSubmitParams = match parse_params(params) {
                Ok(value) => value,
                Err(error) => return failure(error),
            };
            let Some(runtime) = shared.g1.as_ref() else {
                return failure(RpcError::send_unavailable_firmware());
            };
            // A retry of an already accepted request is answered from durable
            // storage before consuming/validating a (possibly already used) quote.
            // It must never cause another transmission.
            if let Some(existing) = {
                let state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
                match state.store.get_job(&params.request_id) {
                    Ok(job) => job,
                    Err(error) => return failure(storage_error(error)),
                }
            } {
                if existing.peer != params.peer || existing.body != params.body {
                    return failure(rpc_error(
                        RpcErrorCode::RequestIdConflict,
                        "同一请求编号已被不同收件人或正文使用",
                    ));
                }
                return success(serde_json::to_value(existing).unwrap_or(Value::Null));
            }
            let quote = {
                let mut runtime = runtime.lock().unwrap_or_else(|p| p.into_inner());
                match runtime.confirm_and_take(&params, SystemClock.now_unix_ms()) {
                    Ok(quote) => quote,
                    Err(error) => return failure(g1_error(error)),
                }
            };
            let request_id = params.request_id.clone();
            let draft = OutboundJobDraft {
                request_id: request_id.clone(),
                peer: params.peer.clone(),
                body: sms_core::Body::new(quote.body.clone()),
                parts: quote.parts.clone(),
                notice_version: quote.notice_version,
                quote_fingerprint: quote.fingerprint.clone(),
                confirmed_at_ms: SystemClock.now_unix_ms(),
            };
            {
                let state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
                if let Ok(pending) = state.store.pending_job_ids() {
                    if pending.iter().any(|id| id != &request_id) {
                        return failure(rpc_error(
                            RpcErrorCode::RateLimited,
                            "前一条短信尚未完成，请等待结果后再发送",
                        ));
                    }
                }
                let outcome = match state.store.create_outbound_job(draft) {
                    Ok(outcome) => outcome,
                    Err(error) => return failure(storage_error(error)),
                };
                if !outcome.created {
                    return success(serde_json::to_value(outcome.job).unwrap_or(Value::Null));
                }
                let parts = (1..=outcome.job.quoted_parts)
                    .map(|part_no| PartTransition {
                        part_no,
                        expected: vec![PartStatus::Pending],
                        next: PartStatus::SentToDevice,
                        device_msg_ref: None,
                        error_code: None,
                    })
                    .collect();
                match state.store.transition_outbound_parts(PartsTransition {
                    request_id: request_id.clone(),
                    expected_job: vec![JobStatus::Queued],
                    next_job: JobStatus::InFlight,
                    error_code: None,
                    parts,
                }) {
                    Ok(_) => {}
                    Err(error) => return failure(storage_error(error)),
                }
            };
            let mut job: JobView;
            let response = {
                let mut runtime = runtime.lock().unwrap_or_else(|p| p.into_inner());
                runtime.transmit(
                    request_id.as_str(),
                    params.peer.as_str(),
                    quote.body.as_str(),
                )
            };
            let mut send_tag: Option<String> = None;
            match response {
                Ok((tag, _seq, response)) if response.ok && response.state == "accepted" => {
                    send_tag = Some(tag);
                    job = match set_all_g1_parts(
                        shared,
                        &request_id,
                        JobStatus::InFlight,
                        JobStatus::DeviceAccepted,
                        &[PartStatus::SentToDevice],
                        PartStatus::DeviceAccepted,
                        None,
                    ) {
                        Ok(job) => job,
                        Err(error) => return failure(storage_error(error)),
                    };
                }
                Ok((_tag, _seq, response)) => {
                    let code = if response.code.is_empty() {
                        "G1_REJECTED".to_owned()
                    } else {
                        response.code
                    };
                    job = match set_all_g1_parts(
                        shared,
                        &request_id,
                        JobStatus::InFlight,
                        JobStatus::Failed,
                        &[PartStatus::Pending, PartStatus::SentToDevice],
                        PartStatus::Failed,
                        Some(code),
                    ) {
                        Ok(job) => job,
                        Err(error) => return failure(storage_error(error)),
                    };
                }
                Err(g1_runtime::G1RuntimeError::Transport) => {
                    job = match set_all_g1_parts(
                        shared,
                        &request_id,
                        JobStatus::InFlight,
                        JobStatus::Unknown,
                        &[PartStatus::Pending, PartStatus::SentToDevice],
                        PartStatus::Unknown,
                        Some("G1_TRANSPORT_UNKNOWN".to_owned()),
                    ) {
                        Ok(job) => job,
                        Err(error) => return failure(storage_error(error)),
                    };
                }
                Err(_) => {
                    job = match set_all_g1_parts(
                        shared,
                        &request_id,
                        JobStatus::InFlight,
                        JobStatus::Failed,
                        &[PartStatus::Pending, PartStatus::SentToDevice],
                        PartStatus::Failed,
                        Some("G1_BRIDGE_ERROR".to_owned()),
                    ) {
                        Ok(job) => job,
                        Err(error) => return failure(storage_error(error)),
                    };
                }
            }
            if let Some(expected_job_tag) = send_tag {
                // Bounded status checks expose early evidence. The background worker
                // continues later, retaining Submitted while reports are incomplete.
                for attempt in 0..6 {
                    if job.status.is_conclusive() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(600));
                    let poll_tag = format!(
                        "poll-{}-{}-{}",
                        std::process::id(),
                        SystemClock.now_unix_ms(),
                        attempt
                    );
                    let response = {
                        let mut runtime = runtime.lock().unwrap_or_else(|p| p.into_inner());
                        runtime.refresh_status(&poll_tag)
                    };
                    let Some(progress) = response
                        .ok()
                        .and_then(|r| sms_transport::g1_protocol::G1Progress::parse(&r))
                    else {
                        continue;
                    };
                    if progress.job.as_deref() != Some(expected_job_tag.as_str()) {
                        continue;
                    }
                    let Some(outcome) =
                        sms_transport::g1_job::progress_outcome(&progress, job.quoted_parts)
                    else {
                        continue;
                    };
                    match apply_g1_progress(shared, &request_id, &outcome) {
                        Ok(Some(updated)) => job = updated,
                        Ok(None) => {}
                        Err(_) => {}
                    }
                }
            }
            success(serde_json::to_value(job).unwrap_or(Value::Null))
        }
        methods::SEND_GET => {
            let params: SendGetParams = match parse_params(params) {
                Ok(v) => v,
                Err(e) => return failure(e),
            };
            let state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            match state.store.get_job(&params.request_id) {
                Ok(Some(job)) => success(serde_json::to_value(job).unwrap_or(Value::Null)),
                Ok(None) => failure(rpc_error(RpcErrorCode::NotFound, "发送任务不存在")),
                Err(error) => failure(storage_error(error)),
            }
        }
        methods::SYSTEM_SHUTDOWN => {
            shared.shutdown.store(true, Ordering::SeqCst);
            success(json!({}))
        }
        _ => failure(rpc_error(RpcErrorCode::UnknownMethod, "未知方法")),
    }
}

fn handle_connection(shared: Arc<Shared>, mut connection: pipe::PipeConnection) {
    let writer = connection.writer.clone();
    safe_log(&shared.home, "IPC client connected");
    let mut hello_done = false;
    loop {
        let frame = match connection.next_frame(Duration::from_secs(3600)) {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                send_response(
                    &writer,
                    RpcResponse::failure(
                        RequestId::new(""),
                        rpc_error(RpcErrorCode::BadFrame, "帧无效或超过 1 MiB"),
                    ),
                );
                let _ = connection.flush();
                break;
            }
            Err(_) => break,
        };
        let text = match std::str::from_utf8(&frame) {
            Ok(text) => text.trim(),
            Err(_) => {
                send_response(
                    &writer,
                    RpcResponse::failure(
                        RequestId::new(""),
                        rpc_error(RpcErrorCode::BadFrame, "帧不是 UTF-8"),
                    ),
                );
                let _ = connection.flush();
                break;
            }
        };
        if text.is_empty() {
            continue;
        }
        let request = match RpcRequest::parse_json(text) {
            Ok(request) => request,
            Err(_) => {
                send_response(
                    &writer,
                    RpcResponse::failure(
                        RequestId::new(""),
                        rpc_error(RpcErrorCode::BadFrame, "JSON 请求无效"),
                    ),
                );
                let _ = connection.flush();
                break;
            }
        };
        if request.validate_envelope().is_err() {
            send_response(
                &writer,
                RpcResponse::failure(
                    request.id,
                    rpc_error(RpcErrorCode::ProtocolIncompatible, "协议版本不兼容"),
                ),
            );
            let _ = connection.flush();
            break;
        }
        if !hello_done {
            if request.method != methods::SYSTEM_HELLO {
                send_response(
                    &writer,
                    RpcResponse::failure(
                        request.id,
                        rpc_error(RpcErrorCode::NotAuthenticated, "请先调用 system.hello"),
                    ),
                );
                continue;
            }
            let params: HelloParams = match parse_params(request.params) {
                Ok(value) => value,
                Err(error) => {
                    send_response(&writer, RpcResponse::failure(request.id, error));
                    continue;
                }
            };
            let protocol = match params.validate() {
                Ok(protocol) => protocol,
                Err(error) => {
                    let code = error.code;
                    let incompatible = code == RpcErrorCode::ProtocolIncompatible;
                    send_response(
                        &writer,
                        RpcResponse::failure(
                            request.id,
                            if incompatible {
                                rpc_error(code, "协议版本不兼容")
                            } else {
                                rpc_error(code, "握手参数无效")
                            },
                        ),
                    );
                    if incompatible {
                        let _ = connection.flush();
                        break;
                    }
                    continue;
                }
            };
            hello_done = true;
            let result = HelloResult {
                protocol,
                daemon_version: DAEMON_VERSION.to_owned(),
                instance_id: shared.instance_id.clone(),
                capabilities: Capabilities::receive_only(),
            };
            send_response(
                &writer,
                RpcResponse::success(
                    request.id,
                    serde_json::to_value(result).unwrap_or(Value::Null),
                ),
            );
            continue;
        }
        if request.method == methods::SYSTEM_HELLO {
            let result = HelloResult {
                protocol: PROTOCOL_VERSION,
                daemon_version: DAEMON_VERSION.to_owned(),
                instance_id: shared.instance_id.clone(),
                capabilities: Capabilities::receive_only(),
            };
            send_response(
                &writer,
                RpcResponse::success(
                    request.id,
                    serde_json::to_value(result).unwrap_or(Value::Null),
                ),
            );
            continue;
        }
        let response = dispatch(
            &shared,
            &writer,
            request.id,
            &request.method,
            request.params,
        );
        if let Some(response) = response {
            send_response(&writer, response);
        }
    }
}

fn ingest_line(shared: &Arc<Shared>, raw: &[u8]) {
    let parsed = parse_smspc_line(raw);
    let SmspcLineResult::Event {
        event, repaired, ..
    } = parsed
    else {
        return;
    };
    match event {
        SmspcEvent::Ready(ready) => mark_heartbeat(shared, Some(ready.ver)),
        SmspcEvent::Alive(_) => mark_heartbeat(shared, None),
        SmspcEvent::Error(_) => set_disconnected(
            shared,
            ConnectionState::Fault,
            ConnectionReason::FirmwareError,
            "模组报告错误",
        ),
        SmspcEvent::Sms(sms) => {
            let now_ms = SystemClock.now_unix_ms();
            let Ok(inbound) =
                inbound_from_sms_event(&sms, now_ms, repaired, MessageId::new(new_public_id()))
            else {
                return;
            };
            mutate_connection(shared, |c| {
                c.last_valid_at = Some(now_dt());
                if c.state == ConnectionState::Degraded {
                    c.state = ConnectionState::Online;
                    c.reason = None;
                    c.last_error = None;
                }
            });
            let mut state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            match state.store.apply_inbound(inbound) {
                Ok(written) if written.inserted => {
                    if let (Some(message), Some(conversation)) =
                        (written.message, written.conversation)
                    {
                        let data = MessageReceivedData {
                            message: message.into(),
                            conversation: conversation.into(),
                        };
                        publish_locked(&mut state, DaemonEvent::MessageReceived(data));
                    }
                }
                Ok(_) => {}
                Err(_) => safe_log(&shared.home, "inbound storage failed"),
            }
        }
        SmspcEvent::Cache(_) | SmspcEvent::Unknown => {}
    }
}

fn replay_file(shared: &Arc<Shared>, path: &Path) -> bool {
    let mut bytes = Vec::new();
    let read = if path.as_os_str() == "-" {
        std::io::stdin().read_to_end(&mut bytes)
    } else {
        File::open(path).and_then(|mut file| file.read_to_end(&mut bytes))
    };
    if read.is_err() {
        safe_log(shared.home.as_path(), "replay source unavailable");
        return false;
    }
    for line in bytes.split(|byte| *byte == b'\n') {
        if shared.shutdown.load(Ordering::SeqCst) {
            break;
        }
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if !line.is_empty() {
            ingest_line(shared, line);
        }
    }
    true
}

fn backoff_sleep(shared: &Shared, index: usize) {
    const DELAYS_MS: [u64; 6] = [500, 1000, 2000, 4000, 8000, 15000];
    let total = DELAYS_MS[index.min(DELAYS_MS.len() - 1)];
    let mut elapsed = 0;
    while elapsed < total && !shared.shutdown.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(100));
        elapsed += 100;
    }
}

fn capture_real(shared: Arc<Shared>, cli_path: PathBuf) {
    let discovery = WindowsDeviceDiscovery::new();
    let explicit = std::env::var("AIR8783H_SMSD_PORT")
        .ok()
        .filter(|value| !value.is_empty());
    let selection = explicit
        .map(PortSelection::Explicit)
        .unwrap_or(PortSelection::Auto);
    let mut failure_index = 0usize;
    while !shared.shutdown.load(Ordering::SeqCst) {
        if shared
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .connection
            .state
            == ConnectionState::Fault
        {
            safe_log(&shared.home, "capture stopped: connection is in Fault");
            return;
        }
        mutate_connection(&shared, |c| {
            if c.state != ConnectionState::Online {
                c.state = ConnectionState::Locating;
                c.reason = None;
                c.last_error = None;
            }
        });
        let port = loop {
            if shared.shutdown.load(Ordering::SeqCst) {
                return;
            }
            if let Ok(ports) = discovery.discover() {
                if let Some(port) = select_port(&ports, &selection) {
                    break port;
                }
            }
            thread::sleep(Duration::from_millis(500));
        };
        set_connecting(&shared, &port.port_name);
        let mut config = LuatosCliConfig::new(cli_path.clone(), port.port_name.clone());
        config.expected_sha256 = Some(BUNDLED_LUATOS_CLI_SHA256.to_owned());
        config.process = ProcessConfig::default();
        let mut source = match LuatosCliSource::spawn(&config) {
            Ok(source) => source,
            Err(error) => {
                let (reason, message) = classify_transport(&error);
                set_disconnected(&shared, ConnectionState::Reconnecting, reason, message);
                backoff_sleep(&shared, failure_index);
                failure_index = (failure_index + 1).min(5);
                continue;
            }
        };
        let mut last_valid = Instant::now();
        let connecting_since = Instant::now();
        let mut reached_online = false;
        let mut online_since: Option<Instant> = None;
        while !shared.shutdown.load(Ordering::SeqCst) {
            match source.next_line() {
                Ok(Some(line)) => {
                    let before = shared
                        .state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .connection
                        .clone();
                    ingest_line(&shared, &line);
                    let after = shared
                        .state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .connection
                        .clone();
                    // Only a valid protocol event advances the host liveness
                    // clock. Noise or quarantined frames must not keep an
                    // Online badge alive after the modem stops heartbeating.
                    if after.last_valid_at != before.last_valid_at {
                        last_valid = Instant::now();
                    }
                    if after.state == ConnectionState::Online {
                        let since = *online_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= Duration::from_secs(60) {
                            failure_index = 0;
                        }
                        reached_online = true;
                    }
                    if after.state == ConnectionState::Fault {
                        break;
                    }
                }
                Ok(None) => {
                    let reason = source
                        .error_category()
                        .unwrap_or(ConnectionReason::EndOfStream);
                    set_disconnected(
                        &shared,
                        ConnectionState::Reconnecting,
                        reason,
                        "模组日志流已结束",
                    );
                    break;
                }
                Err(TransportError::ReadTimeout { .. })
                | Err(TransportError::LineTooLong { .. }) => {
                    // Idle serial log is normal. Oversized lines are isolated without
                    // tearing down the healthy capture stream.
                }
                Err(error) => {
                    let (reason, message) = classify_transport(&error);
                    set_disconnected(&shared, ConnectionState::Reconnecting, reason, message);
                    break;
                }
            }
            if !reached_online && connecting_since.elapsed() > Duration::from_secs(90) {
                set_disconnected(
                    &shared,
                    ConnectionState::Reconnecting,
                    ConnectionReason::HeartbeatTimeout,
                    "等待模组就绪超时",
                );
                break;
            }
            if reached_online && last_valid.elapsed() > Duration::from_secs(75) {
                mutate_connection(&shared, |c| {
                    if c.state == ConnectionState::Online {
                        c.state = ConnectionState::Degraded;
                        c.reason = Some(ConnectionReason::HeartbeatTimeout);
                        c.last_error = Some("心跳延迟".to_owned());
                    }
                });
            }
            if reached_online && last_valid.elapsed() > Duration::from_secs(135) {
                set_disconnected(
                    &shared,
                    ConnectionState::Reconnecting,
                    ConnectionReason::HeartbeatTimeout,
                    "心跳超时",
                );
                break;
            }
        }
        drop(source);
        backoff_sleep(&shared, failure_index);
        failure_index = (failure_index + 1).min(5);
    }
}

fn classify_transport(error: &TransportError) -> (ConnectionReason, &'static str) {
    match error {
        TransportError::AccessDenied => (ConnectionReason::AccessDenied, "串口访问被拒绝"),
        TransportError::PortBusy => (ConnectionReason::PortBusy, "串口被占用"),
        TransportError::CliMissing(_) => (ConnectionReason::CliMissing, "日志解码器缺失"),
        TransportError::CliIntegrity(_) => (ConnectionReason::CliIntegrity, "日志解码器校验失败"),
        TransportError::SpawnFailed(_) => (ConnectionReason::SpawnFailed, "日志抓取启动失败"),
        _ => (ConnectionReason::ChildExited, "日志抓取已断开"),
    }
}

fn resolve_home() -> PathBuf {
    if let Ok(home) = std::env::var("AIR8783H_SMSD_HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home);
        }
    }
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("Air8783H-SMS-RS")
}

fn pipe_name() -> String {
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
    let digest = sha256_hex(identity.as_bytes());
    format!(r"\\.\pipe\air8783h-smsd-v1-{}", &digest[..16])
}

fn resolve_cli() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("AIR8783H_SMSD_CLI") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("resources/bin/luatos-cli.exe"));
            candidates.push(dir.join("../resources/bin/luatos-cli.exe"));
            candidates.push(dir.join("../../resources/bin/luatos-cli.exe"));
            candidates.push(dir.join("../../../resources/bin/luatos-cli.exe"));
        }
    }
    candidates
        .push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources/bin/luatos-cli.exe"));
    candidates.into_iter().find(|path| path.is_file())
}

/// Reconcile the single outstanding G1 send with authenticated device events.
/// Unknown transport outcomes are deliberately not polled or retried here.
fn g1_status_worker(shared: Arc<Shared>) {
    let mut tick = 0u64;
    while !shared.shutdown.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(700));
        let Some(runtime) = shared.g1.as_ref() else {
            continue;
        };
        let pending = {
            let state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            let Ok(ids) = state.store.pending_job_ids() else {
                continue;
            };
            if ids.len() != 1 {
                continue;
            }
            state.store.get_job(&ids[0]).ok().flatten()
        };
        let Some(job) = pending else {
            continue;
        };
        if !matches!(
            job.status,
            JobStatus::InFlight | JobStatus::DeviceAccepted | JobStatus::Submitted
        ) {
            continue;
        }
        tick = tick.wrapping_add(1);
        let poll_tag = format!("reconcile-{}-{}", std::process::id(), tick);
        let response = {
            let mut runtime = runtime.lock().unwrap_or_else(|p| p.into_inner());
            runtime.refresh_status(&poll_tag)
        };
        let Ok(response) = response else {
            continue;
        };
        let Some(progress) = sms_transport::g1_protocol::G1Progress::parse(&response) else {
            continue;
        };
        if progress.job.as_deref()
            != Some(g1_runtime::G1Runtime::send_tag(job.request_id.as_str()).as_str())
        {
            continue;
        }
        let Some(outcome) = sms_transport::g1_job::progress_outcome(&progress, job.quoted_parts)
        else {
            continue;
        };
        let _ = apply_g1_progress(&shared, &job.request_id, &outcome);
    }
}

fn run_daemon() -> ExitCode {
    let home = resolve_home();
    if fs::create_dir_all(home.join("data")).is_err()
        || fs::create_dir_all(home.join("logs")).is_err()
    {
        eprintln!("smsd: cannot create data directory");
        return ExitCode::from(1);
    }
    let db_path = home.join("data").join("sms.db");
    let store = match RedbStore::open(&db_path) {
        Ok(store) => store,
        Err(_) => {
            eprintln!("smsd: cannot open database");
            return ExitCode::from(1);
        }
    };
    let instance_id = new_public_id();
    let initial = ConnectionSnapshot {
        state: ConnectionState::Stopped,
        reason: None,
        port: None,
        firmware_version: None,
        since: Some(now_dt()),
        last_valid_at: None,
        last_error: None,
    };
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            store,
            revision: 0,
            connection: initial,
            subscribers: Vec::new(),
        }),
        g1: if std::env::var("AIR8783H_G1_DISABLE").ok().as_deref() == Some("1") {
            None
        } else {
            // Portable default: discover the VUART and provision/re-pair on a
            // fresh Windows installation without a machine-local marker file.
            let hint = std::env::var("AIR8783H_G1_PORT")
                .ok()
                .filter(|p| !p.trim().is_empty());
            let checkpoint = home.join("data").join("g1-checkpoint.dpapi");
            match g1_runtime::G1Runtime::open_auto(hint.as_deref(), &checkpoint) {
                Ok(runtime) => {
                    safe_log(&home, "G1 authenticated local bridge ready");
                    Some(Mutex::new(runtime))
                }
                Err(_) => {
                    safe_log(&home, "G1 bridge unavailable; keeping receive-only");
                    None
                }
            }
        },
        instance_id: instance_id.clone(),
        shutdown: AtomicBool::new(false),
        home: home.clone(),
    });
    if shared.g1.is_some() {
        let worker_shared = Arc::clone(&shared);
        let _ = thread::Builder::new()
            .name("smsd-g1-status".to_owned())
            .spawn(move || g1_status_worker(worker_shared));
    }
    let name = pipe_name();
    let serve_shared = Arc::clone(&shared);
    let server = thread::Builder::new()
        .name("smsd-pipe".to_owned())
        .spawn(move || {
            if let Err(error) = pipe::serve(&name, move |connection| {
                handle_connection(Arc::clone(&serve_shared), connection);
            }) {
                eprintln!("smsd: IPC server failed: {}", error.kind());
            }
        });
    if server.is_err() {
        eprintln!("smsd: cannot start IPC server");
        return ExitCode::from(1);
    }
    safe_log(&home, "daemon started (receive-only)");
    let capture_shared = Arc::clone(&shared);
    let mut capture_handle: Option<thread::JoinHandle<()>> = None;
    if let Ok(replay) = std::env::var("AIR8783H_SMSD_REPLAY") {
        if !replay.is_empty() {
            let ok = replay_file(&capture_shared, Path::new(&replay));
            if !ok {
                set_disconnected(
                    &capture_shared,
                    ConnectionState::Fault,
                    ConnectionReason::InvalidConfig,
                    "回放源不可用",
                );
            }
        }
    } else {
        let Some(cli_path) = resolve_cli() else {
            set_disconnected(
                &shared,
                ConnectionState::Fault,
                ConnectionReason::CliMissing,
                "未找到随包 luatos-cli.exe",
            );
            safe_log(&home, "CLI missing");
            while !shared.shutdown.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(100));
            }
            return ExitCode::SUCCESS;
        };
        capture_handle = thread::Builder::new()
            .name("smsd-capture".to_owned())
            .spawn(move || capture_real(capture_shared, cli_path))
            .ok();
    }
    while !shared.shutdown.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(100));
    }
    if let Some(handle) = capture_handle {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        if handle.is_finished() {
            let _ = handle.join();
        }
    }
    mutate_connection(&shared, |c| {
        c.state = ConnectionState::Stopped;
        c.reason = None;
    });
    safe_log(&home, "daemon stopped");
    thread::sleep(Duration::from_millis(80));
    ExitCode::SUCCESS
}

fn run_guard() -> ExitCode {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(_) => return ExitCode::from(1),
    };
    let home = resolve_home();
    let _ = fs::create_dir_all(&home);
    let quit_flag = home.join("quit.flag");
    let mut failures = 0u32;
    loop {
        if quit_flag.exists() {
            return ExitCode::SUCCESS;
        }
        let status = std::process::Command::new(&exe).arg("run").status();
        if quit_flag.exists() {
            return ExitCode::SUCCESS;
        }
        match status {
            Ok(status) if status.success() => return ExitCode::SUCCESS,
            _ => {
                failures = (failures + 1).min(5);
                thread::sleep(Duration::from_millis(500 * (1u64 << (failures - 1))));
            }
        }
    }
}

fn import_legacy_command() -> ExitCode {
    let home = resolve_home();
    if fs::create_dir_all(home.join("data")).is_err() {
        eprintln!("smsd: cannot create data directory");
        return ExitCode::from(1);
    }
    let source = std::env::args()
        .nth(2)
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var("USERPROFILE")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("."))
                .join("Documents")
                .join("Air8783H-SMS")
        });
    let store = match RedbStore::open(home.join("data").join("sms.db")) {
        Ok(store) => store,
        Err(_) => {
            eprintln!("smsd: cannot open new database (stop the daemon first)");
            return ExitCode::from(1);
        }
    };
    let mut options = LegacyImportOptions::new(source);
    options.report_path = Some(home.join("migration-report.json"));
    match store.import_legacy(&options) {
        Ok(LegacyImportOutcome::Imported(report)) => {
            println!(
                "migrated messages={} inbound={} outbound={} seen_ids={} rejected={} degraded_time={}",
                report.imported_messages,
                report.imported_inbound,
                report.imported_outbound,
                report.imported_seen_ids,
                report.rejected.len(),
                report.degraded_rows
            );
            ExitCode::SUCCESS
        }
        Ok(LegacyImportOutcome::SkippedAlreadyImported { run_id }) => {
            println!("legacy import already completed run_id={run_id}");
            ExitCode::SUCCESS
        }
        Err(_) => {
            eprintln!("smsd: legacy import failed; old files were not modified");
            ExitCode::from(1)
        }
    }
}

fn export_command() -> ExitCode {
    let home = resolve_home();
    let store = match RedbStore::open(home.join("data").join("sms.db")) {
        Ok(store) => store,
        Err(_) => {
            eprintln!("smsd: cannot open new database (stop the daemon first)");
            return ExitCode::from(1);
        }
    };
    let target = std::env::args()
        .nth(2)
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("exports"));
    match store.export_compatibility_to_dir(&target) {
        Ok(()) => {
            println!("exported sms.csv and sms.txt to {}", target.display());
            ExitCode::SUCCESS
        }
        Err(_) => {
            eprintln!("smsd: export failed; previous export files were left untouched");
            ExitCode::from(1)
        }
    }
}

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("run") => run_daemon(),
        Some("guard") => run_guard(),
        Some("import-legacy") => import_legacy_command(),
        Some("export") => export_command(),
        Some("pipe-name") => {
            println!("{}", pipe_name());
            ExitCode::SUCCESS
        }
        Some("--version") => {
            println!("smsd {DAEMON_VERSION}");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!(
                "usage: smsd <run|guard|import-legacy [source]|export [dir]|pipe-name|--version>"
            );
            ExitCode::from(2)
        }
    }
}
