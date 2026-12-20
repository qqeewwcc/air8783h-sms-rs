//! Domain vocabulary shared by the daemon, storage, transport and DTO layers.
//!
//! The newtypes below deliberately do not trim or normalise their contents.
//! In particular, [`Peer`] is the exact conversation key required by the parity
//! contract; phone-number normalisation must never silently split a thread.

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

macro_rules! string_newtype {
    ($name:ident, $doc:expr) => {
        #[doc = $doc]
        #[derive(
            Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            #[must_use]
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }

            #[must_use]
            pub fn into_inner(self) -> String {
                self.0
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

string_newtype!(
    Peer,
    "Exact, opaque conversation key (the firmware `from` string)."
);
string_newtype!(
    Body,
    "Original message body; newlines, quotes and Unicode are preserved."
);
string_newtype!(
    MessageId,
    "Stable public message identifier exposed to clients."
);
string_newtype!(
    RequestId,
    "Client request id; also used as the idempotency key for outbound jobs."
);
string_newtype!(
    QuoteId,
    "Short-lived quote identifier issued by the daemon."
);

/// Number of unread inbound messages in one conversation.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct UnreadCount(pub u32);

impl UnreadCount {
    pub const ZERO: Self = Self(0);

    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl From<u32> for UnreadCount {
    fn from(value: u32) -> Self {
        Self(value)
    }
}

/// Direction of a stored message. Wire values are exactly `in` / `out`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    In,
    Out,
}

impl Direction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::In => "in",
            Self::Out => "out",
        }
    }
}

impl fmt::Display for Direction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Persisted outbound job state, matching `outbound_jobs.status` and `JobView.status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    InFlight,
    DeviceAccepted,
    Submitted,
    Delivered,
    PartialFailed,
    Failed,
    Unknown,
}

impl JobStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::InFlight => "in_flight",
            Self::DeviceAccepted => "device_accepted",
            Self::Submitted => "submitted",
            Self::Delivered => "delivered",
            Self::PartialFailed => "partial_failed",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }

    #[must_use]
    pub const fn message_status(self) -> MessageStatus {
        match self {
            Self::Queued => MessageStatus::Queued,
            Self::InFlight => MessageStatus::InFlight,
            Self::DeviceAccepted => MessageStatus::DeviceAccepted,
            Self::Submitted => MessageStatus::Submitted,
            Self::Delivered => MessageStatus::Delivered,
            Self::PartialFailed => MessageStatus::PartialFailed,
            Self::Failed => MessageStatus::Failed,
            Self::Unknown => MessageStatus::Unknown,
        }
    }

    /// True when the operator outcome is conclusively known without further
    /// user decision. `unknown` is deliberately not terminal here: the UI must
    /// keep showing it and must never auto-retry it.
    #[must_use]
    pub const fn is_conclusive(self) -> bool {
        matches!(self, Self::Delivered | Self::PartialFailed | Self::Failed)
    }
}

impl fmt::Display for JobStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// State of one outbound part, matching `outbound_parts.status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartStatus {
    Pending,
    SentToDevice,
    DeviceAccepted,
    Submitted,
    Delivered,
    Failed,
    Unknown,
}

impl PartStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::SentToDevice => "sent_to_device",
            Self::DeviceAccepted => "device_accepted",
            Self::Submitted => "submitted",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

/// Status attached to a message DTO.
///
/// Inbound messages use [`MessageStatus::Received`]. Outbound messages use the
/// corresponding [`JobStatus`] so the UI never labels an unconfirmed send as
/// delivered. In particular, `device_accepted` only means the modem accepted
/// the task, not that an SMSC or the recipient accepted it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageStatus {
    Received,
    Queued,
    InFlight,
    DeviceAccepted,
    Submitted,
    Delivered,
    PartialFailed,
    Failed,
    Unknown,
}

impl MessageStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Received => "received",
            Self::Queued => "queued",
            Self::InFlight => "in_flight",
            Self::DeviceAccepted => "device_accepted",
            Self::Submitted => "submitted",
            Self::Delivered => "delivered",
            Self::PartialFailed => "partial_failed",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

/// Core message model. Timestamps are UTC; storage persists epoch milliseconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// Stable public identifier (UUID/ULID string supplied by the daemon).
    pub id: MessageId,
    /// SQLite row id, used as the pagination cursor.
    pub seq: i64,
    pub peer: Peer,
    pub direction: Direction,
    pub body: Body,
    pub occurred_at: DateTime<Utc>,
    pub received_at: DateTime<Utc>,
    pub status: MessageStatus,
    pub job_request_id: Option<RequestId>,
    pub read_at: Option<DateTime<Utc>>,
    pub device_msg_id: Option<String>,
    pub device_cached: bool,
    /// `None` when not produced by the repair path; `Some(false)` is a strict
    /// parse (or non-serial-derived record) when the distinction matters.
    pub repaired: Option<bool>,
}

/// Aggregated conversation summary (derived by grouped queries, never a second
/// mutable source of truth).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conversation {
    pub peer: Peer,
    pub preview: String,
    pub last_message_at: DateTime<Utc>,
    pub last_message_id: MessageId,
    pub unread_count: UnreadCount,
}

/// Input to the idempotent inbound-write transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundMessage {
    pub id: MessageId,
    pub device_msg_id: String,
    pub peer: Peer,
    pub body: Body,
    pub received_at: DateTime<Utc>,
    pub device_cached: bool,
    pub device_meta_time: Option<String>,
    pub repaired: bool,
}

/// Result of the atomic `seen_device_ids` + `messages` write.
///
/// For a duplicate device id, `inserted` is false and both payload fields are
/// `None`; no event or notification may be emitted for a duplicate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundWrite {
    pub inserted: bool,
    pub message: Option<Message>,
    pub conversation: Option<Conversation>,
}

/// Request to clear unread messages, optionally only through an inclusive row id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkReadRequest {
    pub peer: Peer,
    pub through_seq: Option<i64>,
}

/// Outcome of `conversation.markRead`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkReadResult {
    pub peer: Peer,
    pub unread_count: UnreadCount,
    pub changed: bool,
}
