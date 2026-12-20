use std::fs;
use std::path::PathBuf;

use serde_json::Value;
use sms_core::{parse_smspc_line, SmspcEvent, SmspcLineResult};

fn hex_bytes(text: &str) -> Vec<u8> {
    let chars: Vec<u8> = text.bytes().collect();
    assert_eq!(chars.len() % 2, 0);
    chars
        .chunks(2)
        .map(|pair| {
            let digit = |b: u8| -> u8 {
                match b {
                    b'0'..=b'9' => b - b'0',
                    b'a'..=b'f' => b - b'a' + 10,
                    b'A'..=b'F' => b - b'A' + 10,
                    other => panic!("bad hex digit {other}"),
                }
            };
            (digit(pair[0]) << 4) | digit(pair[1])
        })
        .collect()
}

#[test]
fn synthetic_fixture_stream_matches_parser_dispositions() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/smspc");
    let manifest: Value =
        serde_json::from_str(&fs::read_to_string(root.join("expected.json")).unwrap()).unwrap();
    let stream = fs::read(root.join("stream.bin")).unwrap();
    let lines = manifest["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 40);
    let mut events = 0usize;
    let mut ignored = 0usize;
    let mut rejected = 0usize;
    for entry in lines {
        let case_id = entry["case_id"].as_str().unwrap();
        let offset = entry["offset"].as_u64().unwrap() as usize;
        let length = entry["byte_len"].as_u64().unwrap() as usize;
        let raw = &stream[offset..offset + length];
        let result = parse_smspc_line(raw);
        match (entry["disposition"].as_str().unwrap(), &result) {
            (
                "event" | "duplicate_ignored",
                SmspcLineResult::Event {
                    event, repaired, ..
                },
            ) => {
                events += 1;
                assert_eq!(
                    repaired,
                    &entry["repaired"].as_bool().unwrap_or(false),
                    "{case_id}: repaired flag"
                );
                let expected = &entry["event"];
                let kind = expected["type"].as_str().unwrap();
                match (kind, event) {
                    ("ready", SmspcEvent::Ready(e)) => {
                        assert_eq!(e.ver, expected["ver"].as_str().unwrap(), "{case_id}")
                    }
                    ("alive", SmspcEvent::Alive(_)) => {}
                    ("cache", SmspcEvent::Cache(_)) => {}
                    ("error", SmspcEvent::Error(_)) => {}
                    ("sms", SmspcEvent::Sms(e)) => {
                        assert_eq!(e.id.as_deref(), expected["id"].as_str(), "{case_id}: id");
                        assert_eq!(
                            e.from,
                            expected["from"].as_str().unwrap(),
                            "{case_id}: from"
                        );
                        assert_eq!(
                            e.text,
                            expected["text"].as_str().unwrap(),
                            "{case_id}: text"
                        );
                        assert_eq!(
                            e.cached,
                            expected["cached"].as_bool().unwrap_or(false),
                            "{case_id}: cached"
                        );
                    }
                    other => panic!("{case_id}: wrong event type {other:?}"),
                }
            }
            ("ignored", SmspcLineResult::Ignored { .. } | SmspcLineResult::NotSmspc) => {
                ignored += 1
            }
            ("quarantined", SmspcLineResult::Rejected { reason, .. }) => {
                rejected += 1;
                let reason_code = reason.code();
                let expected_reason = entry["reason"].as_str().unwrap();
                if expected_reason == "MISSING_DEVICE_ID" {
                    assert_eq!(reason_code, "MISSING_MESSAGE_ID", "{case_id}");
                }
                if expected_reason == "LINE_TOO_LONG" {
                    assert_eq!(reason_code, "LINE_TOO_LONG", "{case_id}");
                }
            }
            (disposition, result) => panic!("{case_id}: expected {disposition}, got {result:?}"),
        }
    }
    assert_eq!(
        events, 26,
        "24 events + 2 duplicate replays parsed as events"
    );
    assert_eq!(ignored, 9);
    assert_eq!(rejected, 5);

    let probe = hex_bytes(manifest["boundary_probe"]["raw_hex"].as_str().unwrap());
    let SmspcLineResult::Event {
        event: SmspcEvent::Sms(sms),
        repaired: false,
        ..
    } = parse_smspc_line(&probe)
    else {
        panic!("boundary probe must parse as a strict SMS");
    };
    let expected = &manifest["boundary_probe"]["expected_event"];
    assert_eq!(sms.id.as_deref(), expected["id"].as_str());
    assert_eq!(sms.from, expected["from"].as_str().unwrap());
    assert_eq!(sms.text, expected["text"].as_str().unwrap());
}

#[test]
fn truncation_inside_sms_text_is_not_auto_completed() {
    let raw = br#"[2026-01-01 00:00:00.000] I/user.SMSPC {"type":"sms","id":"cut-body-1","from":"10000000000","text":"this body was cut before the closing quote"#;
    let result = parse_smspc_line(raw);
    assert!(
        matches!(result, SmspcLineResult::Rejected { .. }),
        "a truncated text field must be quarantined, got {result:?}"
    );

    // Truncation in a trailing non-body field used by the legacy serial tail
    // quirk can still be repaired; the complete body must match exactly.
    let id_cut = br#"[2026-01-01 00:00:00.000] I/user.SMSPC {"type":"sms","from":"10000000000","text":"complete body","id":"cut-id-"#;
    let SmspcLineResult::Event {
        event: SmspcEvent::Sms(sms),
        repaired: true,
        ..
    } = parse_smspc_line(id_cut)
    else {
        panic!("id-only truncation should remain repairable");
    };
    assert_eq!(sms.text, "complete body");
    assert_eq!(sms.id.as_deref(), Some("cut-id-"));
}
