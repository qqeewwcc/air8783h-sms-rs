//! Bounded parser for raw USB log lines carrying SMSPC firmware events.
//!
//! Security/privacy properties:
//! - Only lines containing the `SMSPC` marker are considered; parsing starts at
//!   the first `{` after that marker.
//! - Raw lines are never included in reject reasons or `Display` output.
//! - Strict JSON+schema validation is attempted first.
//! - Tail repair is deliberately small and mechanical: trim trailing NULs /
//!   whitespace, map a final `!` artifact to `}`, drop trailing garbage after a
//!   closed top-level object, close a dangling quote/brace, then require the
//!   repaired candidate to pass the same event schema. No regex body salvage or
//!   guessing of missing fields is performed.

use std::borrow::Cow;
use std::fmt;

use serde_json::Value;

use crate::smspc::{AliveEvent, CacheEvent, FirmwareErrorEvent, ReadyEvent, SmsEvent, SmspcEvent};

/// Firmware log marker.
pub const SMSPC_MARKER: &[u8] = b"SMSPC";
/// Maximum accepted raw line size (excluding trailing CR/LF), 128 KiB.
pub const MAX_SMSPC_LINE_BYTES: usize = 128 * 1024;

/// UTF-8 lossy boundary callable by the transport/parser caller.
/// Returns `(decoded, had_invalid_utf8)`.
#[must_use]
pub fn decode_lossy_line(raw: &[u8]) -> (Cow<'_, str>, bool) {
    match std::str::from_utf8(raw) {
        Ok(text) => (Cow::Borrowed(text), false),
        Err(_) => (String::from_utf8_lossy(raw), true),
    }
}

/// Non-fatal parser observations. They contain fixed names only, never raw data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParseWarnings {
    pub invalid_utf8: bool,
    pub invalid_alive_seq: bool,
}

/// Classification of a rejected frame. `Display`/`code` never include raw input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RejectReason {
    LineTooLong { limit: usize },
    MissingJsonStart,
    InvalidJson,
    RepairRejected,
    InvalidEventSchema,
    MissingMessageId,
}

impl RejectReason {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::LineTooLong { .. } => "LINE_TOO_LONG",
            Self::MissingJsonStart => "MISSING_JSON_START",
            Self::InvalidJson => "INVALID_JSON",
            Self::RepairRejected => "REPAIR_REJECTED",
            Self::InvalidEventSchema => "INVALID_EVENT_SCHEMA",
            Self::MissingMessageId => "MISSING_MESSAGE_ID",
        }
    }
}

impl fmt::Display for RejectReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineTooLong { limit } => write!(formatter, "LINE_TOO_LONG({limit})"),
            other => formatter.write_str(other.code()),
        }
    }
}

/// Result of attempting to parse one raw log line.
#[derive(Clone, Debug, PartialEq)]
pub enum SmspcLineResult {
    Event {
        event: SmspcEvent,
        repaired: bool,
        warnings: ParseWarnings,
    },
    /// Valid JSON with a known-diagnostic/unknown event type. Payload is not
    /// retained; only a sanitised type label is returned for counters.
    Ignored {
        kind: String,
        warnings: ParseWarnings,
    },
    Rejected {
        reason: RejectReason,
        warnings: ParseWarnings,
    },
    NotSmspc,
}

impl SmspcLineResult {
    #[must_use]
    pub fn event(&self) -> Option<&SmspcEvent> {
        match self {
            Self::Event { event, .. } => Some(event),
            _ => None,
        }
    }

    #[must_use]
    pub fn repaired(&self) -> bool {
        matches!(self, Self::Event { repaired: true, .. })
    }

    #[must_use]
    pub fn warnings(&self) -> ParseWarnings {
        match self {
            Self::Event { warnings, .. }
            | Self::Ignored { warnings, .. }
            | Self::Rejected { warnings, .. } => *warnings,
            Self::NotSmspc => ParseWarnings::default(),
        }
    }
}

/// Parse one raw line from the log source.
#[must_use]
pub fn parse_smspc_line(raw: &[u8]) -> SmspcLineResult {
    let mut end = raw.len();
    while end > 0 && matches!(raw[end - 1], b'\r' | b'\n') {
        end -= 1;
    }
    let line = &raw[..end];

    let Some(marker_pos) = line
        .windows(SMSPC_MARKER.len())
        .position(|window| window == SMSPC_MARKER)
    else {
        return SmspcLineResult::NotSmspc;
    };

    if line.len() > MAX_SMSPC_LINE_BYTES {
        return SmspcLineResult::Rejected {
            reason: RejectReason::LineTooLong {
                limit: MAX_SMSPC_LINE_BYTES,
            },
            warnings: ParseWarnings::default(),
        };
    }

    let mut warnings = ParseWarnings {
        invalid_utf8: std::str::from_utf8(line).is_err(),
        invalid_alive_seq: false,
    };

    let after_marker = &line[marker_pos + SMSPC_MARKER.len()..];
    let Some(rel_brace) = after_marker.iter().position(|&byte| byte == b'{') else {
        return SmspcLineResult::Rejected {
            reason: RejectReason::MissingJsonStart,
            warnings,
        };
    };
    let candidate_bytes = &after_marker[rel_brace..];
    let candidate = String::from_utf8_lossy(candidate_bytes);
    warnings.invalid_utf8 |= matches!(candidate, Cow::Owned(_));

    match serde_json::from_str::<Value>(&candidate) {
        Ok(value) => validate_value(value, false, warnings),
        Err(_) => match repair_tail(&candidate) {
            None => SmspcLineResult::Rejected {
                reason: RejectReason::InvalidJson,
                warnings,
            },
            Some(repaired_text) => match serde_json::from_str::<Value>(&repaired_text) {
                Ok(value) => validate_value(value, true, warnings),
                Err(_) => SmspcLineResult::Rejected {
                    reason: RejectReason::RepairRejected,
                    warnings,
                },
            },
        },
    }
}

fn sanitize_event_kind(kind: &str) -> String {
    let bounded: String = kind
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
        .take(32)
        .collect();
    if bounded.is_empty() {
        "unknown".to_owned()
    } else {
        bounded
    }
}

fn validate_value(value: Value, repaired: bool, mut warnings: ParseWarnings) -> SmspcLineResult {
    let Some(object) = value.as_object() else {
        return SmspcLineResult::Rejected {
            reason: RejectReason::InvalidEventSchema,
            warnings,
        };
    };
    let Some(kind) = object.get("type").and_then(Value::as_str) else {
        return SmspcLineResult::Rejected {
            reason: RejectReason::InvalidEventSchema,
            warnings,
        };
    };

    let schema_error = || SmspcLineResult::Rejected {
        reason: RejectReason::InvalidEventSchema,
        warnings,
    };

    let event = match kind {
        "ready" => match serde_json::from_value::<ReadyEvent>(value) {
            Ok(event) => SmspcEvent::Ready(event),
            Err(_) => return schema_error(),
        },
        "alive" => {
            let n = object.get("n").and_then(Value::as_u64);
            warnings.invalid_alive_seq = n.is_none();
            SmspcEvent::Alive(AliveEvent { n })
        }
        "sms" => match serde_json::from_value::<SmsEvent>(value) {
            Ok(event) => {
                if event.id.as_deref().is_none_or(str::is_empty) {
                    return SmspcLineResult::Rejected {
                        reason: RejectReason::MissingMessageId,
                        warnings,
                    };
                }
                SmspcEvent::Sms(event)
            }
            Err(_) => return schema_error(),
        },
        "cache" => match serde_json::from_value::<CacheEvent>(value) {
            Ok(event) => SmspcEvent::Cache(event),
            Err(_) => return schema_error(),
        },
        "error" => match serde_json::from_value::<FirmwareErrorEvent>(value) {
            Ok(event) => SmspcEvent::Error(event),
            Err(_) => return schema_error(),
        },
        other => {
            return SmspcLineResult::Ignored {
                kind: sanitize_event_kind(other),
                warnings,
            };
        }
    };

    SmspcLineResult::Event {
        event,
        repaired,
        warnings,
    }
}

#[derive(Debug)]
struct TailScan {
    in_string: bool,
    escaped: bool,
    stack: Vec<char>,
    top_level_end: Option<usize>,
    open_string_start: Option<usize>,
}

fn scan_tail(text: &str) -> TailScan {
    let mut in_string = false;
    let mut escaped = false;
    let mut stack = Vec::new();
    let mut top_level_end = None;
    let mut open_string_start = None;

    for (index, ch) in text.char_indices() {
        if top_level_end.is_some() {
            break;
        }
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
                open_string_start = None;
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                open_string_start = Some(index);
            }
            '{' => stack.push('}'),
            '[' => stack.push(']'),
            '}' | ']' if stack.last() == Some(&ch) => {
                stack.pop();
                if stack.is_empty() && ch == '}' {
                    top_level_end = Some(index);
                }
            }
            _ => {}
        }
    }

    TailScan {
        in_string,
        escaped,
        stack,
        top_level_end,
        open_string_start,
    }
}

/// Return the JSON object key whose value is the unterminated string starting
/// at `start`. Used to avoid auto-completing a truncated SMS body.
fn open_string_key(text: &str, start: usize) -> Option<String> {
    let prefix = text.get(..start)?.trim_end();
    let before_colon = prefix.strip_suffix(':')?.trim_end();
    let bytes = before_colon.as_bytes();
    if bytes.last() != Some(&b'"') {
        return None;
    }
    let close = bytes.len() - 1;
    let mut index = close;
    let mut opening = None;
    while index > 0 {
        index -= 1;
        if bytes[index] == b'"' {
            let mut backslashes = 0usize;
            let mut cursor = index;
            while cursor > 0 && bytes[cursor - 1] == b'\\' {
                backslashes += 1;
                cursor -= 1;
            }
            if backslashes.is_multiple_of(2) {
                opening = Some(index);
                break;
            }
        }
    }
    let opening = opening?;
    before_colon.get(opening + 1..close).map(str::to_owned)
}

fn repair_tail(input: &str) -> Option<String> {
    let mut candidate = input
        .trim_end_matches(|ch: char| ch == '\0' || ch.is_whitespace())
        .to_owned();
    if candidate.is_empty() || candidate.len() > MAX_SMSPC_LINE_BYTES + 128 {
        return None;
    }

    let initial_scan = scan_tail(&candidate);

    // NUL/whitespace padding was trimmed above. A complete top-level object
    // followed by any other bytes is not a repairable serial-tail defect:
    // silently truncating would accept corrupted or injected trailing data.
    if let Some(end_index) = initial_scan.top_level_end {
        let end_byte = end_index + '}'.len_utf8();
        if end_byte != candidate.len() {
            return None;
        }
        return serde_json::from_str::<Value>(&candidate)
            .ok()
            .map(|_| candidate);
    }

    // The USB logging tool sometimes renders the final `}` as `!`.
    if candidate.ends_with('!') && !initial_scan.in_string {
        let mut attempt = candidate.clone();
        attempt.pop();
        attempt.push('}');
        if serde_json::from_str::<Value>(&attempt).is_ok() {
            return Some(attempt);
        }
    }

    let scan = scan_tail(&candidate);
    if scan.top_level_end.is_some() || scan.stack.is_empty() || scan.stack.len() > 8 {
        return None;
    }

    if scan.in_string {
        if scan.escaped {
            // A dangling escape cannot be closed without guessing bytes.
            return None;
        }
        // Closing an unclosed `id`/other scalar may preserve a complete body,
        // but auto-closing a truncated `text` would persist a partial SMS.
        if scan
            .open_string_start
            .and_then(|start| open_string_key(&candidate, start))
            .is_some_and(|key| key == "text")
        {
            return None;
        }
        candidate.push('"');
    }

    for closer in scan.stack.iter().rev() {
        candidate.push(*closer);
    }
    if candidate.len() > MAX_SMSPC_LINE_BYTES + 64 {
        return None;
    }

    serde_json::from_str::<Value>(&candidate)
        .ok()
        .map(|_| candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    // parser.rs is stateless (parse_smspc_line only); buffer lines locally
    // to exercise LF/CRLF framing, incomplete tails, and arbitrary chunk splits.
    fn feed_lines(pending: &mut Vec<u8>, chunk: &[u8]) -> Vec<SmspcLineResult> {
        pending.extend_from_slice(chunk);
        let mut results = Vec::new();
        while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = pending.drain(..=pos).collect();
            results.push(parse_smspc_line(&line));
        }
        results
    }

    fn alive(n: u64) -> SmspcLineResult {
        SmspcLineResult::Event {
            event: SmspcEvent::Alive(AliveEvent { n: Some(n) }),
            repaired: false,
            warnings: ParseWarnings::default(),
        }
    }

    fn rejected(reason: RejectReason) -> SmspcLineResult {
        SmspcLineResult::Rejected {
            reason,
            warnings: ParseWarnings::default(),
        }
    }

    #[test]
    fn lf_crlf_accepted_and_incomplete_tail_not_emitted() {
        let mut pending = Vec::new();
        let stream = concat!(
            "SMSPC {\"type\":\"alive\",\"n\":1}\n",
            "SMSPC {\"type\":\"alive\",\"n\":2}\r\n",
            "SMSPC {\"type\":\"alive\",\"n\":3}",
        );

        assert_eq!(
            feed_lines(&mut pending, stream.as_bytes()),
            vec![alive(1), alive(2)]
        );
        assert_eq!(pending, br#"SMSPC {"type":"alive","n":3}"#.as_slice());
        assert_eq!(
            parse_smspc_line(b"SMSPC {\"type\":\"alive\",\"n\":4}\n"),
            alive(4)
        );
        assert_eq!(
            parse_smspc_line(b"SMSPC {\"type\":\"alive\",\"n\":5}\r\n"),
            alive(5)
        );
        assert_eq!(
            parse_smspc_line(b"non-smspc line\r\n"),
            SmspcLineResult::NotSmspc
        );

        assert_eq!(feed_lines(&mut pending, b"\n"), vec![alive(3)]);
        assert!(pending.is_empty());
    }

    #[test]
    fn chunk_splits_match_whole_buffer_parse() {
        let raw = b"h\xc3\xa9llo SMSPC {\"type\":\"alive\",\"n\":42}\r\n";
        let expected = vec![parse_smspc_line(raw)];
        assert_eq!(expected, vec![alive(42)]);

        for split in 0..=raw.len() {
            let mut pending = Vec::new();
            let mut got = feed_lines(&mut pending, &raw[..split]);
            got.extend(feed_lines(&mut pending, &raw[split..]));
            assert_eq!(got, expected, "split mismatch at {split}");
            assert!(pending.is_empty(), "leftover bytes at {split}");
        }

        let mut pending = Vec::new();
        let mut got = Vec::new();
        for (i, byte) in raw.iter().enumerate() {
            let emitted = feed_lines(&mut pending, std::slice::from_ref(byte));
            if i + 1 < raw.len() {
                assert!(emitted.is_empty(), "premature emit at byte {i}");
            }
            got.extend(emitted);
        }
        assert_eq!(got, expected);
        assert!(pending.is_empty());
    }

    #[test]
    fn invalid_truncated_and_oversized_rejected_then_next_valid_parses() {
        let mut oversized = b"SMSPC {\"type\":\"alive\",\"n\":9}".to_vec();
        oversized.resize(MAX_SMSPC_LINE_BYTES + 1, b' ');
        oversized.push(b'\n');

        let mut pending = Vec::new();
        let too_long = RejectReason::LineTooLong {
            limit: MAX_SMSPC_LINE_BYTES,
        };
        assert_eq!(
            feed_lines(&mut pending, &oversized),
            vec![rejected(too_long)]
        );
        assert_eq!(
            too_long.to_string(),
            format!("LINE_TOO_LONG({MAX_SMSPC_LINE_BYTES})")
        );

        let cases: &[(&[u8], RejectReason)] = &[
            (
                b"SMSPC {\"type\":\"sms\",\"id\":\"1\",\"text\":\"part\n",
                RejectReason::InvalidJson,
            ),
            (
                b"SMSPC {\"type\":\"alive\",\"n\":1}SECRET\n",
                RejectReason::InvalidJson,
            ),
            (b"SMSPC no-json\n", RejectReason::MissingJsonStart),
            (b"SMSPC {\"n\":1}\n", RejectReason::InvalidEventSchema),
        ];
        for (input, reason) in cases {
            assert_eq!(feed_lines(&mut pending, input), vec![rejected(*reason)]);
            assert!(!reason.to_string().contains("SECRET"));
            assert!(!reason.to_string().contains("part"));
        }

        assert_eq!(
            feed_lines(&mut pending, b"SMSPC {\"type\":\"alive\",\"n\":99}\r\n"),
            vec![alive(99)]
        );
        assert!(pending.is_empty());
    }
}
