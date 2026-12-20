//! Internal record shapes and composite key encoding for the redb store.

use chrono::{DateTime, Utc};
use redb::TableDefinition;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sms_core::{
    Body, Direction, InboundMessage, JobPartView, JobStatus, JobView, Message, MessageDto,
    MessageId, MessageStatus, PartStatus, Peer, RequestId, SendChannel,
};

use crate::error::{StorageError, StorageResult};

pub(crate) const SCHEMA_VERSION: u32 = 1;

pub(crate) const META: TableDefinition<&str, &str> = TableDefinition::new("meta");
pub(crate) const SCHEMA_MIGRATIONS: TableDefinition<u64, u64> =
    TableDefinition::new("schema_migrations");
pub(crate) const SEEN: TableDefinition<&str, &str> = TableDefinition::new("seen_device_ids");
pub(crate) const MESSAGES: TableDefinition<u64, &str> = TableDefinition::new("messages");
pub(crate) const PUBLIC_IDS: TableDefinition<&str, u64> =
    TableDefinition::new("message_public_ids");
pub(crate) const DEVICE_IDS: TableDefinition<&str, u64> =
    TableDefinition::new("message_device_ids");
pub(crate) const PEER_INDEX: TableDefinition<&[u8], u8> =
    TableDefinition::new("message_peer_index");
pub(crate) const LEGACY_ROWS: TableDefinition<u64, u64> = TableDefinition::new("legacy_row_index");
pub(crate) const PREFERENCES: TableDefinition<&str, &str> = TableDefinition::new("preferences");
pub(crate) const JOBS: TableDefinition<&str, &str> = TableDefinition::new("outbound_jobs");
pub(crate) const PARTS: TableDefinition<&[u8], &str> = TableDefinition::new("outbound_parts");
pub(crate) const LEGACY_RUNS: TableDefinition<u64, &str> =
    TableDefinition::new("legacy_import_runs");

pub(crate) const META_SCHEMA_VERSION: &str = "schema_version";
pub(crate) const META_NEXT_MESSAGE_SEQ: &str = "next_message_seq";
pub(crate) const META_NEXT_LEGACY_RUN_ID: &str = "next_legacy_run_id";
pub(crate) const META_LEGACY_IMPORT_V1: &str = "legacy_import_v1";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SeenRecord {
    pub first_seen_at_ms: i64,
    pub origin: String,
}

impl SeenRecord {
    pub(crate) const ORIGIN_LIVE: &'static str = "live";
    pub(crate) const ORIGIN_CACHED: &'static str = "cached";
    pub(crate) const ORIGIN_LEGACY_SEEN_FILE: &'static str = "legacy_seen_file";
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct MessageRecord {
    pub public_id: String,
    pub peer: String,
    pub direction: Direction,
    pub body: String,
    pub occurred_at_ms: i64,
    pub time_source: String,
    #[serde(default)]
    pub raw_time_text: Option<String>,
    pub received_at_ms: i64,
    #[serde(default)]
    pub device_msg_id: Option<String>,
    #[serde(default)]
    pub device_cached: bool,
    #[serde(default)]
    pub device_meta_time: Option<String>,
    #[serde(default)]
    pub legacy_row_no: Option<u64>,
    #[serde(default)]
    pub job_request_id: Option<String>,
    pub status: MessageStatus,
    #[serde(default)]
    pub status_detail: Option<String>,
    #[serde(default)]
    pub read_at_ms: Option<i64>,
}

impl MessageRecord {
    pub(crate) fn from_inbound(inbound: &InboundMessage) -> Self {
        let timestamp_ms = inbound.received_at.timestamp_millis();
        Self {
            public_id: inbound.id.as_str().to_owned(),
            peer: inbound.peer.as_str().to_owned(),
            direction: Direction::In,
            body: inbound.body.as_str().to_owned(),
            occurred_at_ms: timestamp_ms,
            time_source: "host_receive".to_owned(),
            raw_time_text: None,
            received_at_ms: timestamp_ms,
            device_msg_id: Some(inbound.device_msg_id.clone()),
            device_cached: inbound.device_cached,
            device_meta_time: inbound.device_meta_time.clone(),
            legacy_row_no: None,
            job_request_id: None,
            status: MessageStatus::Received,
            status_detail: inbound.repaired.then(|| "repaired".to_owned()),
            read_at_ms: None,
        }
    }

    pub(crate) fn to_domain(&self, seq: i64, repaired: Option<bool>) -> StorageResult<Message> {
        Ok(Message {
            id: MessageId::new(self.public_id.clone()),
            seq,
            peer: Peer::new(self.peer.clone()),
            direction: self.direction,
            body: Body::new(self.body.clone()),
            occurred_at: datetime_from_ms(self.occurred_at_ms)?,
            received_at: datetime_from_ms(self.received_at_ms)?,
            status: self.status,
            job_request_id: self.job_request_id.clone().map(RequestId::new),
            read_at: self.read_at_ms.map(datetime_from_ms).transpose()?,
            device_msg_id: self.device_msg_id.clone(),
            device_cached: self.device_cached,
            repaired,
        })
    }

    pub(crate) fn to_dto(&self, seq: i64) -> StorageResult<MessageDto> {
        let occurred_at = datetime_from_ms(self.occurred_at_ms)?;
        let received_at = datetime_from_ms(self.received_at_ms)?;
        let read_at = self.read_at_ms.map(datetime_from_ms).transpose()?;
        Ok(MessageDto {
            id: MessageId::new(self.public_id.clone()),
            seq: seq.to_string(),
            peer: Peer::new(self.peer.clone()),
            direction: self.direction,
            body: Body::new(self.body.clone()),
            occurred_at,
            received_at,
            status: self.status,
            status_label: None,
            job_request_id: self.job_request_id.clone().map(RequestId::new),
            read_at,
            repaired: None,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PrefRow {
    pub value: Value,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct JobRecord {
    pub request_id: String,
    pub peer: String,
    pub body: String,
    pub channel: SendChannel,
    pub status: JobStatus,
    pub quoted_parts: u32,
    pub notice_version: u32,
    pub quote_fingerprint: String,
    pub confirmed_at_ms: i64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub message_id: Option<String>,
}

impl JobRecord {
    pub(crate) fn into_view(self, parts: Vec<PartRecord>) -> JobView {
        JobView {
            request_id: RequestId::new(self.request_id),
            peer: Peer::new(self.peer),
            body: Body::new(self.body),
            channel: self.channel,
            status: self.status,
            parts: parts.into_iter().map(PartRecord::into_view).collect(),
            quoted_parts: self.quoted_parts,
            notice_version: self.notice_version,
            error_code: self.error_code,
            message_id: self.message_id.map(MessageId::new),
            confirmed_at_ms: self.confirmed_at_ms,
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PartRecord {
    pub part_no: u32,
    pub body: String,
    pub status: PartStatus,
    #[serde(default)]
    pub device_msg_ref: Option<i64>,
    #[serde(default)]
    pub error_code: Option<String>,
    pub updated_at_ms: i64,
}

impl PartRecord {
    pub(crate) fn into_view(self) -> JobPartView {
        JobPartView {
            part_no: self.part_no,
            body: Body::new(self.body),
            status: self.status,
            device_msg_ref: self.device_msg_ref,
            error_code: self.error_code,
            updated_at_ms: self.updated_at_ms,
        }
    }
}

pub(crate) fn datetime_from_ms(ms: i64) -> StorageResult<DateTime<Utc>> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .ok_or_else(|| StorageError::Corrupted("timestamp is out of range".to_owned()))
}

pub(crate) fn encode_json<T: Serialize>(value: &T) -> StorageResult<String> {
    serde_json::to_string(value)
        .map_err(|error| StorageError::Backend(format!("record encoding failed: {error}")))
}

pub(crate) fn decode_json<T: DeserializeOwned>(raw: &str, what: &str) -> StorageResult<T> {
    serde_json::from_str(raw)
        .map_err(|_| StorageError::Corrupted(format!("{what} record is malformed")))
}

fn peer_prefix(peer: &str) -> StorageResult<Vec<u8>> {
    let len = u32::try_from(peer.len())
        .map_err(|_| StorageError::InvalidInput("peer key is too long".to_owned()))?;
    let mut prefix = Vec::with_capacity(4 + peer.len());
    prefix.extend_from_slice(&len.to_be_bytes());
    prefix.extend_from_slice(peer.as_bytes());
    Ok(prefix)
}

/// Key layout: `peer_len:u32be || peer_utf8 || seq:u64be`.
pub(crate) fn peer_key(peer: &str, seq: u64) -> StorageResult<Vec<u8>> {
    let mut key = peer_prefix(peer)?;
    key.extend_from_slice(&seq.to_be_bytes());
    Ok(key)
}

pub(crate) fn peer_bounds(peer: &str) -> StorageResult<(Vec<u8>, Vec<u8>)> {
    let mut lower = peer_prefix(peer)?;
    lower.extend_from_slice(&0u64.to_be_bytes());
    let mut upper = peer_prefix(peer)?;
    upper.extend_from_slice(&u64::MAX.to_be_bytes());
    Ok((lower, upper))
}

pub(crate) fn decode_peer_key(key: &[u8]) -> StorageResult<(String, u64)> {
    if key.len() < 12 {
        return Err(StorageError::Corrupted(
            "peer index key is truncated".to_owned(),
        ));
    }
    let len = u32::from_be_bytes([key[0], key[1], key[2], key[3]]) as usize;
    if key.len() != 4 + len + 8 {
        return Err(StorageError::Corrupted(
            "peer index key has an invalid length".to_owned(),
        ));
    }
    let peer = std::str::from_utf8(&key[4..4 + len])
        .map_err(|_| StorageError::Corrupted("peer index key is not UTF-8".to_owned()))?
        .to_owned();
    let seq_bytes = &key[4 + len..];
    let mut seq_array = [0u8; 8];
    seq_array.copy_from_slice(seq_bytes);
    Ok((peer, u64::from_be_bytes(seq_array)))
}

/// Key layout: `request_id_len:u32be || request_id_utf8 || part_no:u32be`.
pub(crate) fn part_key(request_id: &str, part_no: u32) -> StorageResult<Vec<u8>> {
    let len = u32::try_from(request_id.len())
        .map_err(|_| StorageError::InvalidInput("request id is too long".to_owned()))?;
    let mut key = Vec::with_capacity(4 + request_id.len() + 4);
    key.extend_from_slice(&len.to_be_bytes());
    key.extend_from_slice(request_id.as_bytes());
    key.extend_from_slice(&part_no.to_be_bytes());
    Ok(key)
}

#[allow(dead_code)]
pub(crate) fn decode_part_key(key: &[u8]) -> StorageResult<(String, u32)> {
    if key.len() < 8 {
        return Err(StorageError::Corrupted(
            "part index key is truncated".to_owned(),
        ));
    }
    let len = u32::from_be_bytes([key[0], key[1], key[2], key[3]]) as usize;
    if key.len() != 4 + len + 4 {
        return Err(StorageError::Corrupted(
            "part index key has an invalid length".to_owned(),
        ));
    }
    let request_id = std::str::from_utf8(&key[4..4 + len])
        .map_err(|_| StorageError::Corrupted("part index key is not UTF-8".to_owned()))?
        .to_owned();
    let part_bytes = &key[4 + len..];
    let part_no = u32::from_be_bytes([part_bytes[0], part_bytes[1], part_bytes[2], part_bytes[3]]);
    Ok((request_id, part_no))
}

#[allow(dead_code)]
pub(crate) fn part_prefix(request_id: &str) -> StorageResult<(Vec<u8>, Vec<u8>)> {
    let len = u32::try_from(request_id.len())
        .map_err(|_| StorageError::InvalidInput("request id is too long".to_owned()))?;
    let mut lower = Vec::with_capacity(4 + request_id.len() + 4);
    lower.extend_from_slice(&len.to_be_bytes());
    lower.extend_from_slice(request_id.as_bytes());
    lower.extend_from_slice(&0u32.to_be_bytes());
    let mut upper = Vec::with_capacity(4 + request_id.len() + 4);
    upper.extend_from_slice(&len.to_be_bytes());
    upper.extend_from_slice(request_id.as_bytes());
    upper.extend_from_slice(&u32::MAX.to_be_bytes());
    Ok((lower, upper))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn err<T>(r: StorageResult<T>, s: &str) {
        match r {
            Err(StorageError::Corrupted(m)) => assert!(m.contains(s), "{m}"),
            _ => panic!("{s}"),
        }
    }
    fn bad_j<T: DeserializeOwned>(raw: &str, w: &str) {
        match decode_json::<T>(raw, w) {
            Err(StorageError::Corrupted(m)) => assert_eq!(m, format!("{w} record is malformed")),
            _ => panic!("expected Corrupted"),
        }
    }
    #[test]
    fn keys_roundtrip_and_malformed() {
        let pk = |p, s| peer_key(p, s).unwrap();
        let rk = |i, n| part_key(i, n).unwrap();
        for p in ["", "+8190", "📞测"] {
            let (lo, hi) = peer_bounds(p).unwrap();
            assert!(lo == pk(p, 0) && hi == pk(p, u64::MAX));
            for s in [0, 1, u64::MAX] {
                let k = pk(p, s);
                assert!(k.len() == 12 + p.len() && lo <= k && k <= hi);
                assert_eq!(decode_peer_key(&k).unwrap(), (p.to_owned(), s));
            }
        }
        assert!(pk("a", u64::MAX) < pk("ab", 0) && pk("a", u64::MAX) < pk("b", 0));
        for i in ["", "r1", "请🚀"] {
            let (lo, hi) = part_prefix(i).unwrap();
            assert!(lo == rk(i, 0) && hi == rk(i, u32::MAX));
            for n in [0, 1, u32::MAX] {
                let k = rk(i, n);
                assert!(k.len() == 8 + i.len() && lo <= k && k <= hi);
                assert_eq!(decode_part_key(&k).unwrap(), (i.to_owned(), n));
            }
        }
        assert!(rk("r", u32::MAX) < rk("r1", 0));
        let (mut pe, mut pa) = (pk("a", 7), rk("a", 3));
        pe.push(0);
        pa.push(0);
        for (k, s) in [
            (&[][..], "trunc"),
            (&[0; 11][..], "trunc"),
            (&[0, 0, 0, 5, 1, 0, 0, 0, 0, 0, 0, 0, 0][..], "invalid"),
            (&pe[..], "invalid"),
            (&[0, 0, 0, 1, 255, 0, 0, 0, 0, 0, 0, 0, 0][..], "UTF-8"),
        ] {
            err(decode_peer_key(k), s);
        }
        for (k, s) in [
            (&[][..], "trunc"),
            (&[0; 7][..], "trunc"),
            (&[0, 0, 0, 5, 1, 0, 0, 0, 0][..], "invalid"),
            (&pa[..], "invalid"),
            (&[0, 0, 0, 1, 255, 0, 0, 0, 0][..], "UTF-8"),
        ] {
            err(decode_part_key(k), s);
        }
        if cfg!(target_pointer_width = "64") {
            err(
                decode_peer_key(&[255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0]),
                "invalid",
            );
            err(
                decode_part_key(&[255, 255, 255, 255, 0, 0, 0, 0]),
                "invalid",
            );
        }
    }
    #[test]
    fn json_and_conversions() {
        let big = format!(r#"{{"b":"{}","#, "SEC".repeat(9000));
        let nest = format!("{}{}", "[".repeat(256), "]".repeat(256));
        for r in ["", "{", big.as_str(), nest.as_str()] {
            bad_j::<MessageRecord>(r, "message");
        }
        bad_j::<JobRecord>(r#"{"s":"SEC"}"#, "job");
        bad_j::<PartRecord>(r#"{"s":"SEC"}"#, "part");
        let min = serde_json::json!({"public_id":"m0","peer":"p","direction":Direction::In,"body":"b","occurred_at_ms":0,"time_source":"h","received_at_ms":0,"status":MessageStatus::Received});
        let m0: MessageRecord = decode_json(&min.to_string(), "message").unwrap();
        assert!(!m0.device_cached && m0.status_detail.is_none() && m0.read_at_ms.is_none());
        let m = MessageRecord {
            public_id: "m1".into(),
            peer: "+81".into(),
            direction: Direction::In,
            body: "hi".into(),
            occurred_at_ms: 0,
            time_source: "h".into(),
            raw_time_text: None,
            received_at_ms: -1,
            device_msg_id: Some("d".into()),
            device_cached: true,
            device_meta_time: None,
            legacy_row_no: Some(7),
            job_request_id: Some("r1".into()),
            status: MessageStatus::Received,
            status_detail: Some("repaired".into()),
            read_at_ms: Some(9),
        };
        let m2: MessageRecord = decode_json(&encode_json(&m).unwrap(), "message").unwrap();
        assert_eq!(
            (
                m2.status_detail.as_deref(),
                m2.device_cached,
                m2.read_at_ms,
                m2.legacy_row_no
            ),
            (Some("repaired"), true, Some(9), Some(7))
        );
        let d = m2.to_domain(i64::MAX, Some(true)).unwrap();
        assert_eq!(
            (d.seq, d.repaired, d.peer.as_str()),
            (i64::MAX, Some(true), "+81")
        );
        assert_eq!(m2.to_domain(i64::MIN, None).unwrap().seq, i64::MIN);
        let dto = m2.to_dto(i64::MAX).unwrap();
        assert_eq!(
            (dto.seq.as_str(), dto.status_label, dto.repaired),
            ("9223372036854775807", None, None)
        );
        err(datetime_from_ms(i64::MAX), "range");
        err(datetime_from_ms(i64::MIN), "range");
        let mut bad = m;
        bad.read_at_ms = Some(i64::MAX);
        err(bad.to_domain(0, None), "range");
        err(bad.to_dto(0), "range");
        let j = JobRecord {
            request_id: "r1".into(),
            peer: "p".into(),
            body: "m".into(),
            channel: SendChannel::UsbLocal,
            status: JobStatus::Queued,
            quoted_parts: 2,
            notice_version: 1,
            quote_fingerprint: "f".into(),
            confirmed_at_ms: 1,
            created_at_ms: 2,
            updated_at_ms: 3,
            error_code: Some("e".into()),
            message_id: Some("m1".into()),
        };
        let j2: JobRecord = decode_json(&encode_json(&j).unwrap(), "job").unwrap();
        assert_eq!(
            (
                j2.error_code.as_deref(),
                j2.message_id.as_deref(),
                j2.quoted_parts
            ),
            (Some("e"), Some("m1"), 2)
        );
        let p = |no, b: &str| PartRecord {
            part_no: no,
            body: b.into(),
            status: PartStatus::Pending,
            device_msg_ref: Some(no as i64),
            error_code: Some("pe".into()),
            updated_at_ms: 9,
        };
        let p2: PartRecord = decode_json(&encode_json(&p(2, "b")).unwrap(), "part").unwrap();
        assert_eq!(
            (p2.part_no, p2.device_msg_ref, p2.error_code.as_deref()),
            (2, Some(2), Some("pe"))
        );
        let v = j2.into_view(vec![p2, p(1, "a"), p(2, "d")]);
        assert_eq!(
            v.parts
                .iter()
                .map(|x| (x.part_no, x.body.as_str()))
                .collect::<Vec<_>>(),
            vec![(2, "b"), (1, "a"), (2, "d")]
        );
        assert_eq!(v.message_id.as_ref().map(MessageId::as_str), Some("m1"));
    }
}
