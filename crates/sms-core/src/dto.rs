//! Wire-facing DTOs shared by daemon IPC and the Tauri/web client.
//!
//! All field names follow the camelCase examples in `docs/architecture.md` §7.
//! Domain timestamps are UTC `DateTime`s and serialise as RFC 3339 strings.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::connection::ConnectionSnapshot;
use crate::model::{
    Body, Conversation, Direction, Message, MessageId, MessageStatus, Peer, RequestId, UnreadCount,
};
use crate::send::{Capabilities, MAX_SEND_UNICODE_SCALARS, SEND_NOTICE_VERSION};

/// Conversation summary embedded in snapshots and `conversation.updated`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationDto {
    pub peer: Peer,
    pub preview: String,
    pub last_message_at: DateTime<Utc>,
    pub last_message_id: MessageId,
    pub unread_count: UnreadCount,
}

impl From<Conversation> for ConversationDto {
    fn from(value: Conversation) -> Self {
        Self {
            peer: value.peer,
            preview: value.preview,
            last_message_at: value.last_message_at,
            last_message_id: value.last_message_id,
            unread_count: value.unread_count,
        }
    }
}

/// Message projection sent over IPC. `seq` is a decimal string so JavaScript
/// clients never lose precision on 64-bit SQLite row ids.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageDto {
    pub id: MessageId,
    pub seq: String,
    pub peer: Peer,
    pub direction: Direction,
    pub body: Body,
    pub occurred_at: DateTime<Utc>,
    pub received_at: DateTime<Utc>,
    pub status: MessageStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_request_id: Option<RequestId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at: Option<DateTime<Utc>>,
    /// Only meaningful for live ingestion/diagnostics; omitted when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repaired: Option<bool>,
}

impl From<Message> for MessageDto {
    fn from(value: Message) -> Self {
        Self {
            id: value.id,
            seq: value.seq.to_string(),
            peer: value.peer,
            direction: value.direction,
            body: value.body,
            occurred_at: value.occurred_at,
            received_at: value.received_at,
            status: value.status,
            status_label: None,
            job_request_id: value.job_request_id,
            read_at: value.read_at,
            repaired: value.repaired,
        }
    }
}

impl From<&Message> for MessageDto {
    fn from(value: &Message) -> Self {
        Self {
            id: value.id.clone(),
            seq: value.seq.to_string(),
            peer: value.peer.clone(),
            direction: value.direction,
            body: value.body.clone(),
            occurred_at: value.occurred_at,
            received_at: value.received_at,
            status: value.status,
            status_label: None,
            job_request_id: value.job_request_id.clone(),
            read_at: value.read_at,
            repaired: value.repaired,
        }
    }
}

/// Wallpaper dimming level. Wire values: `none`, `weak`, `strong`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DimLevel {
    #[default]
    None,
    Weak,
    Strong,
}

/// Close-button policy. The empty string means "ask every time".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CloseAction {
    #[default]
    #[serde(rename = "")]
    Ask,
    #[serde(rename = "minimize")]
    Minimize,
    #[serde(rename = "exit")]
    Exit,
}

/// Persisted window rectangle (logical pixels).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowBounds {
    pub w: u32,
    pub h: u32,
    pub l: i32,
    pub t: i32,
}

impl Default for WindowBounds {
    fn default() -> Self {
        Self {
            w: 1120,
            h: 740,
            l: 0,
            t: 0,
        }
    }
}

/// Non-secret user preferences. Autostart is deliberately absent: its truth is
/// read from the operating system, not from this table/struct.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Preferences {
    #[serde(default)]
    pub background: String,
    #[serde(default)]
    pub dim: DimLevel,
    #[serde(default)]
    pub close_action: CloseAction,
    #[serde(default)]
    pub window: Option<WindowBounds>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            background: String::new(),
            dim: DimLevel::None,
            close_action: CloseAction::Ask,
            window: None,
        }
    }
}

/// Partial update accepted by `settings.update`. Only whitelisted preference
/// fields exist here; secrets can never be written through this DTO.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreferencesPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dim: Option<DimLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_action: Option<CloseAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowBounds>,
}

/// Send-related snapshot metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendState {
    pub max_unicode_scalars: u32,
    pub notice_version: u32,
    pub pending_job_ids: Vec<RequestId>,
}

impl Default for SendState {
    fn default() -> Self {
        Self {
            max_unicode_scalars: MAX_SEND_UNICODE_SCALARS,
            notice_version: SEND_NOTICE_VERSION,
            pending_job_ids: Vec::new(),
        }
    }
}

/// Global counters in the snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotStats {
    pub conversations: u64,
    pub messages: u64,
    pub unread: u64,
}

/// Counters-only diagnostic projection. Raw source lines, bodies, numbers and
/// credentials must never be added to this type.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticSnapshot {
    #[serde(default)]
    pub ignored_frames: u64,
    #[serde(default)]
    pub quarantined_frames: u64,
    #[serde(default)]
    pub repaired_frames: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_code: Option<String>,
}

/// Full metadata snapshot returned by `snapshot.get` / `system.hello` follow-up.
///
/// It intentionally contains conversation summaries rather than all message
/// bodies; per-conversation history is fetched through `messages.list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSnapshot {
    pub schema_version: u32,
    pub protocol: u16,
    pub revision: u64,
    pub instance_id: String,
    pub daemon_version: String,
    pub server_time: DateTime<Utc>,
    pub connection: ConnectionSnapshot,
    pub capabilities: Capabilities,
    pub send: SendState,
    pub stats: SnapshotStats,
    pub preferences: Preferences,
    pub conversations: Vec<ConversationDto>,
}
