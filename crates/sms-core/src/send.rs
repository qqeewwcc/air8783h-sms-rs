//! Sending capability gate, quote/confirmation/job shapes and the provider port.
//!
//! Foundation status: these are shared contracts, not a send implementation.
//! The only admitted channel is `usb_local`; there is no public-MQTT variant,
//! fallback, or code path here that could transmit a real SMS. `sms_tx` is
//! false by default and must only become true after an authenticated local
//! bridge explicitly advertises and is paired for it.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::model::{Body, JobStatus, MessageId, PartStatus, Peer, QuoteId, RequestId};

/// Product safety cap on the trimmed input, counted in Unicode scalar values.
pub const MAX_SEND_UNICODE_SCALARS: u32 = 1080;
/// Version of the fee/parts confirmation wording.
pub const SEND_NOTICE_VERSION: u32 = 1;
/// Current firmware provides no local transmit bridge.
pub const FIRMWARE_LOCAL_BRIDGE_REQUIRED: &str = "FIRMWARE_LOCAL_BRIDGE_REQUIRED";
/// Maximum number of quoted parts permitted by schema v1.
pub const MAX_SEND_PARTS: u32 = 64;
/// Server-side quote lifetime in milliseconds.
pub const QUOTE_TTL_MS: i64 = 120_000;

/// The only send channel in v1. Serialises as `usb_local`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendChannel {
    #[default]
    UsbLocal,
}

/// Capabilities exposed in snapshots and `system.hello`.
///
/// `Default` is the receive-only G0 posture: `sms_tx == false` with an explicit
/// reason, and no delivery-report claim.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub sms_receive: bool,
    pub sms_tx: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sms_tx_reason: Option<String>,
    pub delivery_report: bool,
}

impl Capabilities {
    /// Current firmware and G0 posture: receive works, local transmit does not.
    #[must_use]
    pub fn receive_only() -> Self {
        Self {
            sms_receive: true,
            sms_tx: false,
            sms_tx_reason: Some(FIRMWARE_LOCAL_BRIDGE_REQUIRED.to_owned()),
            delivery_report: false,
        }
    }
}

impl Default for Capabilities {
    fn default() -> Self {
        Self::receive_only()
    }
}

/// Product wording for the mandatory second confirmation. `parts` is the quoted
/// part count returned by a future authenticated local bridge's plan call.
#[must_use]
pub fn send_notice_text(parts: u32) -> String {
    format!(
        "本次通过 SIM 卡运营商短信发送，预计 {parts} 条，可能按 {parts} 条扣套餐内短信额度或计费；实际费用以运营商账单为准。是否继续？"
    )
}

/// Parameters of `send.quote` (and of the provider's read-only planning call).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendQuoteParams {
    pub peer: Peer,
    pub body: Body,
}

/// Successful `send.quote` result. `fingerprint` is computed by the daemon from
/// canonical `(peer, body, channel, parts, noticeVersion)`; this foundation
/// only reserves its wire shape and does not claim to issue quotes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendQuoteResult {
    pub quote_id: QuoteId,
    pub channel: SendChannel,
    /// Estimated number of operator-billed SMS parts.
    pub parts: u32,
    /// Planning encoding reported by a Unicode-capable local bridge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<crate::planning::SmsEncoding>,
    pub notice_version: u32,
    pub notice_text: String,
    /// UTC epoch milliseconds after which the daemon must reject the quote.
    pub expires_at_ms: i64,
    pub fingerprint: String,
}

/// Parameters of `send.submit`. `confirmed` must be strictly `true` and is never
/// defaulted by Rust or by the UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendSubmitParams {
    pub request_id: RequestId,
    pub quote_id: QuoteId,
    pub peer: Peer,
    pub body: Body,
    pub confirmed: bool,
}

/// Parameters of `send.get`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendGetParams {
    pub request_id: RequestId,
}

/// Read-only segmentation plan returned by a provider. Planning must never
/// transmit anything.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendPlan {
    pub parts: Vec<Body>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub algorithm_version: Option<String>,
}

/// Errors from a send capability provider. Quote/confirmation/job persistence
/// errors are daemon RPC concerns and are mapped separately.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum SendError {
    #[error("current firmware does not expose an authenticated local SMS transmit bridge")]
    UnavailableFirmware,
    #[error("invalid send request: {0}")]
    InvalidRequest(String),
    #[error("send provider internal error: {0}")]
    Internal(String),
}

/// Capability and planning port for the future local bridge.
///
/// The default receive-only implementation is [`ReceiveOnlySendProvider`].
/// A real implementation is gated on G1 firmware work and must not infer
/// capability from a firmware version string or fall back to public MQTT.
/// Persisted submission/query orchestration is added with the send service,
/// not in this foundation milestone.
pub trait SendProvider: Send + Sync {
    /// Current truthful capability set.
    fn capabilities(&self) -> Capabilities;
    /// Estimate parts without sending. Must fail with `UnavailableFirmware`
    /// whenever `sms_tx` is false.
    fn plan(&self, request: &SendQuoteParams) -> Result<SendPlan, SendError>;
}

/// G0/default provider: reports receive-only and refuses every send plan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReceiveOnlySendProvider;

impl SendProvider for ReceiveOnlySendProvider {
    fn capabilities(&self) -> Capabilities {
        Capabilities::receive_only()
    }

    fn plan(&self, _request: &SendQuoteParams) -> Result<SendPlan, SendError> {
        Err(SendError::UnavailableFirmware)
    }
}

/// One part of an outbound job. The body is the final planned/sent segment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobPartView {
    pub part_no: u32,
    pub body: Body,
    pub status: PartStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_msg_ref: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    pub updated_at_ms: i64,
}

/// Durable outbound job projection returned by `send.submit` / `send.get` and
/// carried by `send.updated`. Times are explicit UTC epoch milliseconds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobView {
    pub request_id: RequestId,
    pub peer: Peer,
    pub body: Body,
    pub channel: SendChannel,
    pub status: JobStatus,
    pub parts: Vec<JobPartView>,
    pub quoted_parts: u32,
    pub notice_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    /// Public id of the materialised outbound message row, when one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<MessageId>,
    pub confirmed_at_ms: i64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Persistence input for a user-confirmed outbound job.
///
/// The daemon's send service is responsible for quote/TTL/fingerprint and
/// strict `confirmed:true` validation before constructing this draft. Storage
/// persists the draft atomically and enforces request-id idempotency/conflict.
/// G0 never constructs a real draft for hardware transmission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundJobDraft {
    pub request_id: RequestId,
    pub peer: Peer,
    pub body: Body,
    /// Final planned parts in send order; must contain 1..=64 non-empty parts.
    pub parts: Vec<Body>,
    pub notice_version: u32,
    pub quote_fingerprint: String,
    pub confirmed_at_ms: i64,
}
