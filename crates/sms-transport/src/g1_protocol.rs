//! Pure authenticated protocol for the G1 local-USB firmware bridge.
//! This module performs no serial I/O and never claims delivery without a report.

use serde_json::Value;
use sha2::{Digest, Sha256};

/// A validated 64-character lowercase hexadecimal device token. Debug is redacted.
#[derive(Clone)]
pub struct G1Token {
    raw: String,
}

impl std::fmt::Debug for G1Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("G1Token([REDACTED])")
    }
}

impl G1Token {
    pub fn parse(text: &str) -> Result<Self, G1Error> {
        if text.len() != 64
            || !text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(G1Error::InvalidToken);
        }
        Ok(Self {
            raw: text.to_owned(),
        })
    }

    #[cfg(test)]
    pub(crate) fn test_raw(&self) -> &str {
        &self.raw
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = left.len() ^ right.len();
    for i in 0..left.len().max(right.len()) {
        let a = left.get(i).copied().unwrap_or(0);
        let b = right.get(i).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum G1Delivery {
    /// The modem accepted the task; no network result is known yet.
    Accepted,
    /// SMS_SENT reported successful SMSC submission, but no delivery report yet.
    Submitted,
    /// Matching SMS_REPORT status 0 after successful submission.
    Delivered,
    /// Submission or delivery report explicitly failed, or status invalid.
    Failed,
    /// No trustworthy outcome; never automatically retry an unknown send.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct G1Response {
    pub ok: bool,
    pub code: String,
    pub state: String,
    pub parts: u64,
    pub detail: String,
    pub delivery: G1Delivery,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct G1Report {
    pub msg_ref: u32,
    pub status: i64,
}

/// Durable progress journal from G1 v2 firmware. `event_seq` lets the host
/// observe a stable snapshot keyed to one send request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct G1Progress {
    pub job: Option<String>,
    pub event_seq: u64,
    pub sent_ok: Option<bool>,
    pub sent_msg_ref: Option<u32>,
    pub sent_error_code: Option<i64>,
    pub reports: Vec<G1Report>,
}

impl G1Progress {
    pub fn parse(response: &G1Response) -> Option<Self> {
        if !response.ok
            || response.state != "ready"
            || !response.detail.starts_with("g1-bridge-0.2")
        {
            return None;
        }
        let mut job = None;
        let mut event_seq = None;
        let mut sent_ok = None;
        let mut sent_msg_ref = None;
        let mut sent_error_code = None;
        let mut reports = Vec::new();
        for field in response.detail.split(';').skip(1) {
            if let Some(v) = field.strip_prefix("job=") {
                if v != "none" && !v.is_empty() {
                    job = Some(v.to_owned());
                }
            } else if let Some(v) = field.strip_prefix("event_seq=") {
                event_seq = v.parse::<u64>().ok();
            } else if let Some(v) = field.strip_prefix("sent=") {
                if v != "none" {
                    let j: Value = serde_json::from_str(v).ok()?;
                    sent_ok = j.get("result").and_then(Value::as_bool);
                    sent_msg_ref = j.get("msg_ref").and_then(Value::as_u64).map(|n| n as u32);
                    sent_error_code = j.get("error_code").and_then(Value::as_i64);
                }
            } else if let Some(v) = field.strip_prefix("pairs=") {
                if v != "none" {
                    let nums: Vec<&str> = v.split(',').collect();
                    if !nums.len().is_multiple_of(2) {
                        return None;
                    }
                    let (pairs, _) = nums.as_chunks::<2>();
                    for pair in pairs {
                        reports.push(G1Report {
                            msg_ref: pair[0].parse::<u32>().ok()?,
                            status: pair[1].parse::<i64>().ok()?,
                        });
                    }
                }
            }
        }
        Some(Self {
            job,
            event_seq: event_seq?,
            sent_ok,
            sent_msg_ref,
            sent_error_code,
            reports,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum G1Error {
    InvalidToken,
    InvalidInput,
    SequenceExhausted,
    InvalidResponse,
    BadMac,
    WrongRequest,
    Transport,
}

impl std::fmt::Display for G1Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidToken => "invalid G1 pairing token",
            Self::InvalidInput => "invalid G1 request input",
            Self::SequenceExhausted => "G1 request sequence exhausted",
            Self::InvalidResponse => "invalid G1 bridge response",
            Self::BadMac => "invalid G1 response authentication",
            Self::WrongRequest => "unexpected G1 response correlation",
            Self::Transport => "G1 local transport failed or timed out",
        })
    }
}
impl std::error::Error for G1Error {}

fn canonical(fields: &[String]) -> String {
    fields
        .iter()
        .map(|v| format!("{}:{}", v.len(), v))
        .collect::<Vec<_>>()
        .join("|")
}

fn digest_hex(token: &G1Token, fields: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.raw.as_bytes());
    hasher.update(b"\n");
    hasher.update(canonical(fields).as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub struct G1Client {
    token: G1Token,
    next_seq: u64,
}

impl G1Client {
    pub const MAX_SEQ: u64 = 9_007_199_254_740_991;
    pub fn new(token: G1Token, last_used_seq: u64) -> Result<Self, G1Error> {
        if last_used_seq > Self::MAX_SEQ {
            return Err(G1Error::SequenceExhausted);
        }
        Ok(Self {
            token,
            next_seq: last_used_seq,
        })
    }

    pub fn build_request(
        &mut self,
        req: &str,
        cmd: &str,
        to: &str,
        body: &str,
    ) -> Result<(u64, String), G1Error> {
        let valid_req = (1..=48).contains(&req.len())
            && req
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !valid_req || body.contains(['\n', '\r']) || to.contains(['\n', '\r']) {
            return Err(G1Error::InvalidInput);
        }
        let seq = self
            .next_seq
            .checked_add(1)
            .filter(|s| *s <= Self::MAX_SEQ)
            .ok_or(G1Error::SequenceExhausted)?;
        let fields: Vec<String> = ["req", "1", req, &seq.to_string(), cmd, to, body]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mac = digest_hex(&self.token, &fields);
        let line =
            serde_json::json!({"v":1,"req":req,"seq":seq,"cmd":cmd,"to":to,"body":body,"mac":mac})
                .to_string();
        self.next_seq = seq;
        Ok((seq, line))
    }

    pub fn last_used_seq(&self) -> u64 {
        self.next_seq
    }

    pub(crate) fn token_raw(&self) -> &str {
        &self.token.raw
    }

    pub fn verify_response(&self, line: &str, req: &str, seq: u64) -> Result<G1Response, G1Error> {
        let value: Value = serde_json::from_str(line).map_err(|_| G1Error::InvalidResponse)?;
        let obj = value.as_object().ok_or(G1Error::InvalidResponse)?;
        if obj.get("v").and_then(Value::as_u64) != Some(1)
            || obj.get("req").and_then(Value::as_str) != Some(req)
            || obj.get("seq").and_then(Value::as_u64) != Some(seq)
        {
            return Err(G1Error::WrongRequest);
        }
        let ok = obj
            .get("ok")
            .and_then(Value::as_bool)
            .ok_or(G1Error::InvalidResponse)?;
        let code = obj
            .get("code")
            .and_then(Value::as_str)
            .ok_or(G1Error::InvalidResponse)?;
        let state = obj
            .get("state")
            .and_then(Value::as_str)
            .ok_or(G1Error::InvalidResponse)?;
        let parts = obj
            .get("parts")
            .and_then(Value::as_u64)
            .ok_or(G1Error::InvalidResponse)?;
        let detail = obj
            .get("detail")
            .and_then(Value::as_str)
            .ok_or(G1Error::InvalidResponse)?;
        let mac = obj
            .get("mac")
            .and_then(Value::as_str)
            .ok_or(G1Error::InvalidResponse)?;
        let fields: Vec<String> = [
            "resp",
            "1",
            req,
            &seq.to_string(),
            if ok { "true" } else { "false" },
            code,
            state,
            &parts.to_string(),
            detail,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let expected_mac = digest_hex(&self.token, &fields);
        if !constant_time_eq(mac.as_bytes(), expected_mac.as_bytes()) {
            return Err(G1Error::BadMac);
        }
        let delivery = classify_delivery(ok, state, detail);
        Ok(G1Response {
            ok,
            code: code.to_owned(),
            state: state.to_owned(),
            parts,
            detail: detail.to_owned(),
            delivery,
        })
    }

    /// One request/one response exchange. The sequence is consumed before I/O;
    /// a transport failure is therefore an unknown outcome, never auto-retried.
    pub fn transact<S: std::io::Read + std::io::Write + ?Sized>(
        &mut self,
        io: &mut S,
        req: &str,
        cmd: &str,
        to: &str,
        body: &str,
    ) -> Result<(u64, G1Response), G1Error> {
        let (seq, line) = self.build_request(req, cmd, to, body)?;
        io.write_all(line.as_bytes())
            .map_err(|_| G1Error::Transport)?;
        io.write_all(b"\n")
            .and_then(|()| io.flush())
            .map_err(|_| G1Error::Transport)?;
        let mut response = Vec::with_capacity(256);
        let mut byte = [0u8; 1];
        loop {
            io.read_exact(&mut byte).map_err(|_| G1Error::Transport)?;
            if byte[0] == b'\n' {
                break;
            }
            if response.len() >= 4096 {
                return Err(G1Error::InvalidResponse);
            }
            response.push(byte[0]);
        }
        if response.last() == Some(&b'\r') {
            response.pop();
        }
        let text = std::str::from_utf8(&response).map_err(|_| G1Error::InvalidResponse)?;
        Ok((seq, self.verify_response(text, req, seq)?))
    }
}

fn classify_delivery(ok: bool, state: &str, detail: &str) -> G1Delivery {
    if !ok {
        return if state == "rejected" {
            G1Delivery::Unknown
        } else {
            G1Delivery::Failed
        };
    }
    let Some((_, tail)) = detail.split_once(';') else {
        return if state == "accepted" {
            G1Delivery::Accepted
        } else {
            G1Delivery::Unknown
        };
    };
    let mut sent: Option<Value> = None;
    let mut report: Option<Value> = None;
    for part in tail.split(';') {
        if let Some(raw) = part.strip_prefix("sent=") {
            if raw != "none" {
                sent = serde_json::from_str(raw).ok();
            }
        } else if let Some(raw) = part.strip_prefix("report=") {
            if raw != "none" {
                report = serde_json::from_str(raw).ok();
            }
        }
    }
    let Some(sent) = sent else {
        return if state == "accepted" {
            G1Delivery::Accepted
        } else {
            G1Delivery::Unknown
        };
    };
    if sent.get("result").and_then(Value::as_bool) != Some(true) {
        return G1Delivery::Failed;
    }
    let Some(report) = report else {
        return G1Delivery::Submitted;
    };
    let status = report.get("status").and_then(Value::as_i64);
    if sent.get("msg_ref").and_then(Value::as_u64) != report.get("msg_ref").and_then(Value::as_u64)
    {
        return G1Delivery::Unknown;
    }
    match status {
        Some(0) => G1Delivery::Delivered,
        Some(_) => G1Delivery::Failed,
        None => G1Delivery::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn token_and_request_mac_match_host_python_vector() {
        let token = G1Token::parse(&"ab".repeat(32)).unwrap();
        assert_eq!(format!("{token:?}"), "G1Token([REDACTED])");
        assert!(G1Token::parse("AB").is_err());
        let mut client = G1Client::new(token.clone(), 4).unwrap();
        let (seq, line) = client.build_request("loop-ping-1", "ping", "", "").unwrap();
        assert_eq!(seq, 5);
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            v["mac"],
            "2569e55aea667981dd4233a3c01b5edd7c57e93c738f236ec5e29995e8e7ef14"
        );
        assert_eq!(
            v["mac"],
            digest_hex(
                &token,
                &["req", "1", "loop-ping-1", "5", "ping", "", ""].map(str::to_owned)
            )
        );
        assert!(!line.contains(&token.raw));
        assert!(client.build_request("bad\n", "ping", "", "").is_err());
        let mut max = G1Client::new(token, G1Client::MAX_SEQ).unwrap();
        assert_eq!(
            max.build_request("x", "ping", "", ""),
            Err(G1Error::SequenceExhausted)
        );
    }
    #[test]
    fn delivery_only_claims_what_events_prove() {
        let detail = r#"g1-bridge-0.1.0;sent={"error_code":0,"result":true,"msg_ref":49,"rp_cause":0};report={"msg_ref":49,"status":0}"#;
        assert_eq!(
            classify_delivery(true, "accepted", detail),
            G1Delivery::Delivered
        );
        assert_eq!(
            classify_delivery(true, "accepted", "v;sent=none;report=none"),
            G1Delivery::Accepted
        );
        assert_eq!(
            classify_delivery(
                true,
                "accepted",
                r#"v;sent={"result":true,"msg_ref":49};report=none"#
            ),
            G1Delivery::Submitted
        );
        assert_eq!(
            classify_delivery(
                true,
                "accepted",
                r#"v;sent={"result":true,"msg_ref":49};report={"msg_ref":48,"status":0}"#
            ),
            G1Delivery::Unknown
        );
        assert_eq!(
            classify_delivery(
                true,
                "accepted",
                r#"v;sent={"result":true,"msg_ref":49};report={"msg_ref":49,"status":32}"#
            ),
            G1Delivery::Failed
        );
        assert_eq!(classify_delivery(false, "failed", ""), G1Delivery::Failed);
        assert_eq!(
            classify_delivery(false, "rejected", ""),
            G1Delivery::Unknown
        );
    }
    #[test]
    fn response_rejects_tamper_and_wrong_request() {
        let token = G1Token::parse(&"ab".repeat(32)).unwrap();
        let client = G1Client::new(token.clone(), 0).unwrap();
        let fields = [
            "resp", "1", "r1", "1", "false", "REPLAY", "rejected", "0", "",
        ]
        .map(str::to_owned);
        let mac = digest_hex(&token, &fields);
        let good = serde_json::json!({"v":1,"req":"r1","seq":1,"ok":false,"code":"REPLAY","state":"rejected","parts":0,"detail":"","mac":mac}).to_string();
        let parsed = client.verify_response(&good, "r1", 1).unwrap();
        assert_eq!((parsed.ok, parsed.delivery), (false, G1Delivery::Unknown));
        assert_eq!(
            client
                .verify_response(&good.replace("REPLAY", "OK"), "r1", 1)
                .unwrap_err(),
            G1Error::BadMac
        );
        assert_eq!(
            client.verify_response(&good, "r2", 1).unwrap_err(),
            G1Error::WrongRequest
        );
        assert_eq!(
            client.verify_response("not json", "r1", 1).unwrap_err(),
            G1Error::InvalidResponse
        );
    }
}
