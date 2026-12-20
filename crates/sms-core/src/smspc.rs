//! Typed SMSPC firmware events and a lossless raw envelope.
//!
//! This module currently defines the shared wire shapes only. Strict parsing
//! of captured lines, bounded tail repair, resynchronisation, source-line
//! scanning and quarantine accounting belong to the parser milestone.
//!
//! `SmspcEnvelope` is lossless for unknown event types (for example `diag`,
//! `mqtt`, `sip`), while `SmspcEvent` decodes the known receive-path events.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

/// Lossless raw envelope: the JSON object's `type` plus every other field.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SmspcEnvelope {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}

impl SmspcEnvelope {
    /// Strict JSON object parsing only (no serial-tail repair).
    pub fn parse_json(input: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(input)
    }
}

/// Known firmware events plus an `Unknown` marker for ignored event types.
///
/// `Unknown` intentionally drops the payload; use `SmspcEnvelope` when raw
/// fields must be preserved for counting or sanitised diagnostics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SmspcEvent {
    Ready(ReadyEvent),
    Alive(AliveEvent),
    Sms(SmsEvent),
    Cache(CacheEvent),
    Error(FirmwareErrorEvent),
    #[serde(other)]
    Unknown,
}

impl SmspcEvent {
    /// Strict JSON parsing of one typed event (no serial-tail repair).
    pub fn parse_json(input: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(input)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyEvent {
    pub ver: String,
}

/// Firmware heartbeat. `n` is optional at this layer because the contract keeps
/// missing/invalid sequence numbers as diagnostics rather than dropping the
/// heartbeat; the parser/state machine decides that policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AliveEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u64>,
}

/// Firmware `meta_time` is either textual metadata or enqueue Unix seconds for
/// a cached replay. It is never treated as a trustworthy host timestamp.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DeviceMetaTime {
    Text(String),
    UnixSeconds(i64),
}

/// One `type:"sms"` event. `id`, `cached`, `meta_time` are optional on the wire;
/// a missing/empty id is handled as quarantined by the ingest layer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SmsEvent {
    pub from: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "is_false",
        serialize_with = "serialize_cached",
        deserialize_with = "deserialize_cached"
    )]
    pub cached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta_time: Option<DeviceMetaTime>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn serialize_cached<S>(value: &bool, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_u8(u8::from(*value))
}

fn deserialize_cached<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum CachedWire {
        Bool(bool),
        Integer(i64),
        Text(String),
    }

    let wire = Option::<CachedWire>::deserialize(deserializer)?;
    match wire {
        None => Ok(false),
        Some(CachedWire::Bool(value)) => Ok(value),
        Some(CachedWire::Integer(0)) => Ok(false),
        Some(CachedWire::Integer(1)) => Ok(true),
        Some(CachedWire::Text(value)) if value == "0" || value.is_empty() => Ok(false),
        Some(CachedWire::Text(value)) if value == "1" => Ok(true),
        Some(_) => Err(serde::de::Error::custom(
            "`cached` must be absent, 0/1, a boolean, or \"0\"/\"1\"",
        )),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheEvent {
    pub flushed: u64,
    pub pending: u64,
}

/// Firmware-reported error. `msg` is retained as an untrusted, bounded diagnostic
/// string by the state machine and must never be emitted as raw log content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareErrorEvent {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "message",
        alias = "err"
    )]
    pub msg: Option<String>,
}
