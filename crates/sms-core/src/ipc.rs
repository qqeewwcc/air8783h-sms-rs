//! Daemon IPC protocol v1: JSON-RPC-style envelopes, method payloads and the
//! server-notification event union.
//!
//! This module defines the shared wire contract only; the named-pipe server,
//! authentication/hello enforcement, revision pump and method handlers belong
//! to `smsd`.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::connection::ConnectionSnapshot;
use crate::dto::{ConversationDto, DiagnosticSnapshot, MessageDto, Preferences, PreferencesPatch};
use crate::model::{MarkReadResult, Peer, RequestId};
use crate::send::JobView;

/// Negotiated IPC main version. A breaking change increments this and the pipe
/// name. `v` in every request/response/notification is this protocol version.
pub const PROTOCOL_VERSION: u16 = 1;
/// SQLite schema version exposed as `snapshot.schemaVersion`.
pub const SCHEMA_VERSION: u32 = 1;
/// Maximum UTF-8 JSON frame size accepted on the named pipe (1 MiB).
pub const MAX_IPC_FRAME_BYTES: usize = 1024 * 1024;
pub const DEFAULT_MESSAGE_PAGE_LIMIT: u32 = 100;
pub const MAX_MESSAGE_PAGE_LIMIT: u32 = 200;
pub const MAX_SEARCH_LIMIT: u32 = 100;

/// Documented method names for v1.
pub mod methods {
    pub const SYSTEM_HELLO: &str = "system.hello";
    pub const SNAPSHOT_GET: &str = "snapshot.get";
    pub const MESSAGES_LIST: &str = "messages.list";
    pub const CONVERSATION_MARK_READ: &str = "conversation.markRead";
    pub const CONVERSATIONS_SEARCH: &str = "conversations.search";
    pub const SEND_QUOTE: &str = "send.quote";
    pub const SEND_SUBMIT: &str = "send.submit";
    pub const SEND_GET: &str = "send.get";
    pub const SETTINGS_UPDATE: &str = "settings.update";
    pub const SYSTEM_SHUTDOWN: &str = "system.shutdown";
}

/// Choose the only supported protocol version when the client's inclusive range
/// contains it; otherwise negotiation fails with `PROTOCOL_INCOMPATIBLE`.
#[must_use]
pub const fn negotiate_protocol(protocol_min: u16, protocol_max: u16) -> Option<u16> {
    if protocol_min <= PROTOCOL_VERSION && PROTOCOL_VERSION <= protocol_max {
        Some(PROTOCOL_VERSION)
    } else {
        None
    }
}

fn empty_params() -> Value {
    Value::Object(Map::new())
}

fn deserialize_params<'de, D>(deserializer: D) -> Result<Value, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Null => Ok(empty_params()),
        Value::Object(_) => Ok(value),
        _ => Err(serde::de::Error::custom(
            "RPC request `params` must be a JSON object or null",
        )),
    }
}

pub fn validate_protocol_version(v: u16) -> Result<(), RpcError> {
    if v == PROTOCOL_VERSION {
        Ok(())
    } else {
        Err(RpcError::new(
            RpcErrorCode::ProtocolIncompatible,
            format!("unsupported protocol version: {v}"),
            false,
        ))
    }
}

/// Client request frame: `{"v":1,"id":"...","method":"snapshot.get","params":{}}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RpcRequest {
    pub v: u16,
    pub id: RequestId,
    pub method: String,
    #[serde(default = "empty_params", deserialize_with = "deserialize_params")]
    pub params: Value,
}

impl RpcRequest {
    #[must_use]
    pub fn new(id: RequestId, method: impl Into<String>, params: Value) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id,
            method: method.into(),
            params,
        }
    }

    pub fn parse_json(input: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(input)
    }

    pub fn validate_envelope(&self) -> Result<(), RpcError> {
        validate_protocol_version(self.v)
    }
}

/// Successful response payload (without the `ok` discriminator).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RpcSuccess {
    pub v: u16,
    pub id: RequestId,
    pub result: Value,
}

/// Failed response payload (without the `ok` discriminator).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RpcFailure {
    pub v: u16,
    pub id: RequestId,
    pub error: RpcError,
}

/// Response frame, serialised as either
/// `{"v":1,"id":"...","ok":true,"result":{...}}` or
/// `{"v":1,"id":"...","ok":false,"error":{...}}`.
#[derive(Clone, Debug, PartialEq)]
pub enum RpcResponse {
    Success(RpcSuccess),
    Failure(RpcFailure),
}

impl RpcResponse {
    #[must_use]
    pub fn success(id: RequestId, result: Value) -> Self {
        Self::Success(RpcSuccess {
            v: PROTOCOL_VERSION,
            id,
            result,
        })
    }

    #[must_use]
    pub fn failure(id: RequestId, error: RpcError) -> Self {
        Self::Failure(RpcFailure {
            v: PROTOCOL_VERSION,
            id,
            error,
        })
    }
}

impl Serialize for RpcResponse {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        struct SuccessWire<'a> {
            v: u16,
            id: &'a RequestId,
            ok: bool,
            result: &'a Value,
        }

        #[derive(Serialize)]
        struct FailureWire<'a> {
            v: u16,
            id: &'a RequestId,
            ok: bool,
            error: &'a RpcError,
        }

        match self {
            Self::Success(success) => SuccessWire {
                v: success.v,
                id: &success.id,
                ok: true,
                result: &success.result,
            }
            .serialize(serializer),
            Self::Failure(failure) => FailureWire {
                v: failure.v,
                id: &failure.id,
                ok: false,
                error: &failure.error,
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for RpcResponse {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Probe {
            v: u16,
            id: RequestId,
            ok: bool,
        }

        let value = Value::deserialize(deserializer)?;
        let object = value
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("RPC response must be a JSON object"))?;
        let probe: Probe =
            serde_json::from_value(value.clone()).map_err(serde::de::Error::custom)?;
        if probe.ok {
            if object.contains_key("error") {
                return Err(serde::de::Error::custom(
                    "success response must not contain `error`",
                ));
            }
            let result = object
                .get("result")
                .cloned()
                .ok_or_else(|| serde::de::Error::custom("success response is missing `result`"))?;
            Ok(Self::Success(RpcSuccess {
                v: probe.v,
                id: probe.id,
                result,
            }))
        } else {
            if object.contains_key("result") {
                return Err(serde::de::Error::custom(
                    "failure response must not contain `result`",
                ));
            }
            let error_value = object
                .get("error")
                .cloned()
                .ok_or_else(|| serde::de::Error::custom("failure response is missing `error`"))?;
            let error: RpcError =
                serde_json::from_value(error_value).map_err(serde::de::Error::custom)?;
            Ok(Self::Failure(RpcFailure {
                v: probe.v,
                id: probe.id,
                error,
            }))
        }
    }
}

/// Stable RPC error codes. Unknown future codes decode as `Unknown` so an older
/// client can still show the accompanying message instead of dropping the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RpcErrorCode {
    BadFrame,
    BadRequest,
    ProtocolIncompatible,
    NotAuthenticated,
    UnknownMethod,
    InvalidArgument,
    NotFound,
    RequestIdConflict,
    QuoteExpired,
    QuoteMismatch,
    ConfirmationRequired,
    SendUnavailableFirmware,
    RateLimited,
    Internal,
    #[serde(other)]
    Unknown,
}

impl RpcErrorCode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BadFrame => "BAD_FRAME",
            Self::BadRequest => "BAD_REQUEST",
            Self::ProtocolIncompatible => "PROTOCOL_INCOMPATIBLE",
            Self::NotAuthenticated => "NOT_AUTHENTICATED",
            Self::UnknownMethod => "UNKNOWN_METHOD",
            Self::InvalidArgument => "INVALID_ARGUMENT",
            Self::NotFound => "NOT_FOUND",
            Self::RequestIdConflict => "REQUEST_ID_CONFLICT",
            Self::QuoteExpired => "QUOTE_EXPIRED",
            Self::QuoteMismatch => "QUOTE_MISMATCH",
            Self::ConfirmationRequired => "CONFIRMATION_REQUIRED",
            Self::SendUnavailableFirmware => "SEND_UNAVAILABLE_FIRMWARE",
            Self::RateLimited => "RATE_LIMITED",
            Self::Internal => "INTERNAL",
            Self::Unknown => "UNKNOWN",
        }
    }
}

/// Error object embedded in a failed response. Messages must never contain SMS
/// bodies, credentials or raw device output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: RpcErrorCode,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
}

impl RpcError {
    #[must_use]
    pub fn new(code: RpcErrorCode, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
        }
    }

    /// Canonical receive-only refusal for quote/submit.
    #[must_use]
    pub fn send_unavailable_firmware() -> Self {
        Self::new(
            RpcErrorCode::SendUnavailableFirmware,
            "当前固件未启用本地发送桥",
            false,
        )
    }
}

// ---------------------------------------------------------------------------
// Method parameter/result payloads
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyParams {}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmptyResult {}

pub type SnapshotGetParams = EmptyParams;
pub type SystemShutdownParams = EmptyParams;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "camelCase")]
pub struct HelloParams {
    pub protocol_min: u16,
    pub protocol_max: u16,
    /// `"tauri"` for the thin desktop client.
    pub client_kind: String,
    pub client_version: String,
}

impl HelloParams {
    pub fn validate(&self) -> Result<u16, RpcError> {
        if self.protocol_min > self.protocol_max {
            return Err(RpcError::new(
                RpcErrorCode::InvalidArgument,
                "protocolMin must be <= protocolMax",
                false,
            ));
        }
        negotiate_protocol(self.protocol_min, self.protocol_max).ok_or_else(|| {
            RpcError::new(
                RpcErrorCode::ProtocolIncompatible,
                "no compatible protocol version",
                false,
            )
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelloResult {
    pub protocol: u16,
    pub daemon_version: String,
    pub instance_id: String,
    pub capabilities: crate::send::Capabilities,
}

/// Optional fields are omitted when serialising; missing fields decode as `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "camelCase")]
pub struct MessagesListParams {
    pub peer: Peer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

fn resolve_limit(limit: Option<u32>, default: u32, max: u32) -> Result<u32, RpcError> {
    let value = limit.unwrap_or(default);
    if value == 0 || value > max {
        return Err(RpcError::new(
            RpcErrorCode::InvalidArgument,
            format!("limit must be in 1..={max}"),
            false,
        ));
    }
    Ok(value)
}

impl MessagesListParams {
    pub fn resolved_limit(&self) -> Result<u32, RpcError> {
        resolve_limit(
            self.limit,
            DEFAULT_MESSAGE_PAGE_LIMIT,
            MAX_MESSAGE_PAGE_LIMIT,
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagesListResult {
    pub items: Vec<MessageDto>,
    /// `null` when there are no older rows; otherwise the next row-id cursor.
    pub next_before_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "camelCase")]
pub struct ConversationMarkReadParams {
    pub peer: Peer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_id: Option<String>,
}

// `conversation.markRead` returns the shared `MarkReadResult` model DTO.
pub type ConversationMarkReadResult = MarkReadResult;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "camelCase")]
pub struct ConversationsSearchParams {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl ConversationsSearchParams {
    pub fn resolved_limit(&self) -> Result<u32, RpcError> {
        resolve_limit(self.limit, MAX_SEARCH_LIMIT, MAX_SEARCH_LIMIT)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationsSearchResult {
    pub peers: Vec<Peer>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "camelCase")]
pub struct SettingsUpdateParams {
    pub patch: PreferencesPatch,
}

// Response payloads typed for method dispatch:
// - system.hello            -> HelloResult
// - snapshot.get            -> AppSnapshot
// - messages.list           -> MessagesListResult
// - conversation.markRead   -> ConversationMarkReadResult
// - conversations.search    -> ConversationsSearchResult
// - send.quote              -> SendQuoteResult
// - send.submit / send.get  -> JobView
// - settings.update         -> Preferences
// - system.shutdown         -> EmptyResult
//
// `SendQuoteParams` and `SendSubmitParams` are defined in `send.rs` so the
// confirmation rules and quote wire shape stay in one module.

// ---------------------------------------------------------------------------
// Server notifications and typed event data
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageReceivedData {
    pub message: MessageDto,
    pub conversation: ConversationDto,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageUpdatedData {
    pub message: MessageDto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ResyncReason {
    Lagged,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResyncRequiredData {
    pub reason: ResyncReason,
}

/// Typed event union. `data` for each variant follows `docs/architecture.md` §7.6:
///
/// - `message.received`     -> `MessageReceivedData`
/// - `message.updated`      -> `MessageUpdatedData`
/// - `conversation.updated` -> `ConversationDto`
/// - `connection.changed`   -> `ConnectionSnapshot`
/// - `send.updated`         -> `JobView`
/// - `settings.updated`     -> `Preferences`
/// - `diagnostic.changed`   -> `DiagnosticSnapshot`
/// - `resync_required`      -> `ResyncRequiredData`
///
/// Unknown event names are preserved losslessly in `Unknown` so older clients
/// can ignore them without failing the frame.
#[derive(Clone, Debug, PartialEq)]
pub enum DaemonEvent {
    MessageReceived(MessageReceivedData),
    MessageUpdated(MessageUpdatedData),
    ConversationUpdated(ConversationDto),
    ConnectionChanged(ConnectionSnapshot),
    SendUpdated(JobView),
    SettingsUpdated(Preferences),
    DiagnosticChanged(DiagnosticSnapshot),
    ResyncRequired(ResyncRequiredData),
    Unknown { name: String, data: Value },
}

impl DaemonEvent {
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::MessageReceived(_) => "message.received",
            Self::MessageUpdated(_) => "message.updated",
            Self::ConversationUpdated(_) => "conversation.updated",
            Self::ConnectionChanged(_) => "connection.changed",
            Self::SendUpdated(_) => "send.updated",
            Self::SettingsUpdated(_) => "settings.updated",
            Self::DiagnosticChanged(_) => "diagnostic.changed",
            Self::ResyncRequired(_) => "resync_required",
            Self::Unknown { name, .. } => name.as_str(),
        }
    }
}

#[derive(Serialize)]
struct EventFields<'a, T: Serialize> {
    event: &'a str,
    data: &'a T,
}

impl Serialize for DaemonEvent {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::MessageReceived(data) => EventFields {
                event: "message.received",
                data,
            }
            .serialize(serializer),
            Self::MessageUpdated(data) => EventFields {
                event: "message.updated",
                data,
            }
            .serialize(serializer),
            Self::ConversationUpdated(data) => EventFields {
                event: "conversation.updated",
                data,
            }
            .serialize(serializer),
            Self::ConnectionChanged(data) => EventFields {
                event: "connection.changed",
                data,
            }
            .serialize(serializer),
            Self::SendUpdated(data) => EventFields {
                event: "send.updated",
                data,
            }
            .serialize(serializer),
            Self::SettingsUpdated(data) => EventFields {
                event: "settings.updated",
                data,
            }
            .serialize(serializer),
            Self::DiagnosticChanged(data) => EventFields {
                event: "diagnostic.changed",
                data,
            }
            .serialize(serializer),
            Self::ResyncRequired(data) => EventFields {
                event: "resync_required",
                data,
            }
            .serialize(serializer),
            Self::Unknown { name, data } => EventFields {
                event: name.as_str(),
                data,
            }
            .serialize(serializer),
        }
    }
}

fn decode_event(event: String, data: Value) -> Result<DaemonEvent, serde_json::Error> {
    match event.as_str() {
        "message.received" => serde_json::from_value(data).map(DaemonEvent::MessageReceived),
        "message.updated" => serde_json::from_value(data).map(DaemonEvent::MessageUpdated),
        "conversation.updated" => {
            serde_json::from_value(data).map(DaemonEvent::ConversationUpdated)
        }
        "connection.changed" => serde_json::from_value(data).map(DaemonEvent::ConnectionChanged),
        "send.updated" => serde_json::from_value(data).map(DaemonEvent::SendUpdated),
        "settings.updated" => serde_json::from_value(data).map(DaemonEvent::SettingsUpdated),
        "diagnostic.changed" => serde_json::from_value(data).map(DaemonEvent::DiagnosticChanged),
        "resync_required" => serde_json::from_value(data).map(DaemonEvent::ResyncRequired),
        other => Ok(DaemonEvent::Unknown {
            name: other.to_owned(),
            data,
        }),
    }
}

impl<'de> Deserialize<'de> for DaemonEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Wire {
            event: String,
            data: Value,
        }

        let wire = Wire::deserialize(deserializer)?;
        decode_event(wire.event, wire.data).map_err(serde::de::Error::custom)
    }
}

/// Server notification frame:
/// `{"v":1,"event":"message.received","revision":38,"data":{...}}`.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerNotification {
    pub v: u16,
    /// Monotonic per-daemon-instance event cursor; not a SQLite schema version.
    pub revision: u64,
    pub event: DaemonEvent,
}

impl ServerNotification {
    #[must_use]
    pub fn new(revision: u64, event: DaemonEvent) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            revision,
            event,
        }
    }
}

#[derive(Serialize)]
struct NotificationFields<'a> {
    v: u16,
    event: &'a str,
    revision: u64,
    data: &'a Value,
}

impl Serialize for ServerNotification {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let event_value = serde_json::to_value(&self.event).map_err(serde::ser::Error::custom)?;
        let event_name = event_value
            .get("event")
            .and_then(Value::as_str)
            .ok_or_else(|| serde::ser::Error::custom("serialised event is missing its name"))?;
        let data = event_value.get("data").cloned().unwrap_or(Value::Null);
        NotificationFields {
            v: self.v,
            event: event_name,
            revision: self.revision,
            data: &data,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ServerNotification {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Wire {
            v: u16,
            event: String,
            revision: u64,
            data: Value,
        }

        let wire = Wire::deserialize(deserializer)?;
        let event = decode_event(wire.event, wire.data).map_err(serde::de::Error::custom)?;
        Ok(Self {
            v: wire.v,
            revision: wire.revision,
            event,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rpc_response_rejects_both_result_and_error() {
        let ok_both =
            r#"{"v":1,"id":"r1","ok":true,"result":{},"error":{"code":"INTERNAL","message":"x"}}"#;
        assert!(serde_json::from_str::<RpcResponse>(ok_both).is_err());

        let err_both =
            r#"{"v":1,"id":"r1","ok":false,"result":{},"error":{"code":"INTERNAL","message":"x"}}"#;
        assert!(serde_json::from_str::<RpcResponse>(err_both).is_err());
    }

    #[test]
    fn rpc_request_normalizes_null_params_and_rejects_non_object() {
        let req =
            RpcRequest::parse_json(r#"{"v":1,"id":"r1","method":"snapshot.get","params":null}"#)
                .unwrap();
        assert_eq!(req.params, Value::Object(Map::new()));
        assert!(
            RpcRequest::parse_json(r#"{"v":1,"id":"r1","method":"snapshot.get","params":[]}"#)
                .is_err()
        );
    }

    #[test]
    fn limit_and_protocol_validation() {
        assert_eq!(resolve_limit(None, 100, 200).unwrap(), 100);
        assert_eq!(resolve_limit(Some(200), 100, 200).unwrap(), 200);
        for bad in [0, 201, u32::MAX] {
            let err = resolve_limit(Some(bad), 100, 200).unwrap_err();
            assert_eq!(err.code, RpcErrorCode::InvalidArgument);
        }
        assert_eq!(
            validate_protocol_version(2).unwrap_err().code,
            RpcErrorCode::ProtocolIncompatible
        );
    }

    #[test]
    fn hello_params_validates_min_max_range() {
        let bad = HelloParams {
            protocol_min: 2,
            protocol_max: 1,
            client_kind: "tauri".into(),
            client_version: "0.1.0".into(),
        };
        assert_eq!(
            bad.validate().unwrap_err().code,
            RpcErrorCode::InvalidArgument
        );
    }

    #[test]
    fn unknown_fields_denied_on_params_but_allowed_on_notifications() {
        let bad = r#"{"query":"hi","extra":1}"#;
        assert!(serde_json::from_str::<ConversationsSearchParams>(bad).is_err());

        assert!(serde_json::from_str::<EmptyParams>(r#"{"extra":1}"#).is_err());
        assert_eq!(
            serde_json::from_str::<EmptyParams>("{}").unwrap(),
            EmptyParams::default()
        );
        assert!(RpcRequest::parse_json(
            r#"{"v":1,"id":"r1","method":"snapshot.get","params":{},"extra":1}"#
        )
        .is_err());

        let notif = r#"{"v":1,"event":"future.event","revision":1,"data":{"k":"v"}}"#;
        assert!(serde_json::from_str::<ServerNotification>(notif).is_ok());
    }

    #[test]
    fn public_envelope_and_limit_helpers_enforce_boundaries() {
        for bad in [0, 2, u16::MAX] {
            let mut request = RpcRequest::new(RequestId::new("r1"), "snapshot.get", json!({}));
            request.v = bad;
            assert_eq!(
                request.validate_envelope().unwrap_err().code,
                RpcErrorCode::ProtocolIncompatible
            );
        }
        let valid = RpcRequest::new(RequestId::new("r1"), "snapshot.get", json!({}));
        assert!(valid.validate_envelope().is_ok());

        let messages = MessagesListParams::default();
        assert_eq!(
            messages.resolved_limit().unwrap(),
            DEFAULT_MESSAGE_PAGE_LIMIT
        );
        for bad in [0, MAX_MESSAGE_PAGE_LIMIT + 1, u32::MAX] {
            let params = MessagesListParams {
                limit: Some(bad),
                ..MessagesListParams::default()
            };
            assert_eq!(
                params.resolved_limit().unwrap_err().code,
                RpcErrorCode::InvalidArgument
            );
        }

        let search = ConversationsSearchParams::default();
        assert_eq!(search.resolved_limit().unwrap(), MAX_SEARCH_LIMIT);
        for bad in [0, MAX_SEARCH_LIMIT + 1, u32::MAX] {
            let params = ConversationsSearchParams {
                limit: Some(bad),
                ..ConversationsSearchParams::default()
            };
            assert_eq!(
                params.resolved_limit().unwrap_err().code,
                RpcErrorCode::InvalidArgument
            );
        }
    }

    #[test]
    fn valid_hello_range_negotiates_v1_and_incompatible_range_is_rejected() {
        let valid = HelloParams {
            protocol_min: 1,
            protocol_max: 2,
            client_kind: "tauri".into(),
            client_version: "0.1.0".into(),
        };
        assert_eq!(valid.validate().unwrap(), PROTOCOL_VERSION);

        let incompatible = HelloParams {
            protocol_max: 3,
            protocol_min: 2,
            ..valid
        };
        assert_eq!(
            incompatible.validate().unwrap_err().code,
            RpcErrorCode::ProtocolIncompatible
        );
    }
}
