//! Pure conversion from a validated firmware SMS event to the storage input.

use chrono::{DateTime, Utc};

use crate::error::CoreError;
use crate::model::{Body, InboundMessage, MessageId, Peer};
use crate::smspc::{DeviceMetaTime, SmsEvent};

/// Build the immutable inbound record for one parsed `sms` event.
///
/// The daemon supplies the clock-derived `received_at_ms` and a unique public
/// `id`. Body bytes/text are preserved exactly (including newlines/emoji), and
/// the firmware metadata time is stored as opaque audit text, never as the
/// authoritative timestamp.
pub fn inbound_from_sms_event(
    event: &SmsEvent,
    received_at_ms: i64,
    repaired: bool,
    id: MessageId,
) -> Result<InboundMessage, CoreError> {
    let device_msg_id = event
        .id
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| CoreError::InvalidInput("sms event is missing a non-empty id".to_owned()))?;
    let received_at = DateTime::<Utc>::from_timestamp_millis(received_at_ms)
        .ok_or_else(|| CoreError::InvalidInput("received_at_ms is out of range".to_owned()))?;
    let device_meta_time = event.meta_time.as_ref().map(|value| match value {
        DeviceMetaTime::Text(text) => text.clone(),
        DeviceMetaTime::UnixSeconds(seconds) => seconds.to_string(),
    });

    Ok(InboundMessage {
        id,
        device_msg_id: device_msg_id.to_owned(),
        peer: Peer::new(event.from.clone()),
        body: Body::new(event.text.clone()),
        received_at,
        device_cached: event.cached,
        device_meta_time,
        repaired,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_MS: i64 = 1_700_000_000_123;

    fn ev(id: Option<&str>, from: &str, text: &str) -> SmsEvent {
        SmsEvent {
            from: from.to_owned(),
            text: text.to_owned(),
            id: id.map(str::to_owned),
            cached: false,
            meta_time: None,
        }
    }

    fn assert_invalid(res: Result<InboundMessage, CoreError>, expected: &str) {
        match res {
            Err(CoreError::InvalidInput(msg)) => assert_eq!(msg, expected),
            Err(other) => panic!("expected InvalidInput({expected:?}), got Err({other:?})"),
            Ok(msg) => panic!("expected InvalidInput({expected:?}), got Ok({msg:?})"),
        }
    }

    #[test]
    fn maps_normal_inbound_sms_preserving_fields_and_text() {
        let text = "line 1\nline 2\r\nemoji: 😀🇯🇵\tend";
        let msg = inbound_from_sms_event(
            &ev(Some("dev-42"), "+819012345678", text),
            SAMPLE_MS,
            false,
            MessageId::new("pub-1"),
        )
        .expect("valid event should map");
        assert_eq!(
            msg,
            InboundMessage {
                id: MessageId::new("pub-1"),
                device_msg_id: "dev-42".to_owned(),
                peer: Peer::new("+819012345678"),
                body: Body::new(text),
                received_at: DateTime::<Utc>::from_timestamp_millis(SAMPLE_MS).unwrap(),
                device_cached: false,
                device_meta_time: None,
                repaired: false,
            }
        );
        assert_eq!(msg.received_at.timestamp_millis(), SAMPLE_MS);
    }

    #[test]
    fn mapping_is_deterministic_and_keeps_distinct_device_ids_separate() {
        let e1 = ev(Some("dev-1"), "+14155550100", "same body");
        let first = inbound_from_sms_event(&e1, SAMPLE_MS, false, MessageId::new("pub-a")).unwrap();
        let replay =
            inbound_from_sms_event(&e1, SAMPLE_MS, false, MessageId::new("pub-a")).unwrap();
        assert_eq!(first, replay);

        let re_id = inbound_from_sms_event(&e1, SAMPLE_MS, false, MessageId::new("pub-b")).unwrap();
        assert_ne!(first.id, re_id.id);
        assert_eq!(first.device_msg_id, re_id.device_msg_id);

        let e2 = ev(Some("dev-2"), "+14155550100", "same body");
        let second =
            inbound_from_sms_event(&e2, SAMPLE_MS, false, MessageId::new("pub-a")).unwrap();
        assert_ne!(first, second);
        assert_eq!(second.device_msg_id, "dev-2");
        assert_eq!((&first.peer, &first.body), (&second.peer, &second.body));
    }

    #[test]
    fn preserves_empty_whitespace_long_bodies_and_unusual_peers() {
        let long_body = "héllo 😀\n".repeat(10_000);
        for body in ["", "   \t\r\n  ", long_body.as_str()] {
            let msg = inbound_from_sms_event(
                &ev(Some("d"), "+1", body),
                SAMPLE_MS,
                false,
                MessageId::new("p"),
            )
            .unwrap();
            assert_eq!(msg.body.as_str(), body);
        }
        for peer in [
            "",
            "   ",
            "  +81 90-1234-5678  ",
            "BankAlert-OTP",
            "12345",
            "📞+1/sms:αβγ",
        ] {
            let msg = inbound_from_sms_event(
                &ev(Some("d"), peer, "hi"),
                SAMPLE_MS,
                false,
                MessageId::new("p"),
            )
            .unwrap();
            assert_eq!(msg.peer.as_str(), peer);
        }
    }

    #[test]
    fn validates_device_id_and_keeps_whitespace_id() {
        for missing in [None, Some("")] {
            let res = inbound_from_sms_event(
                &ev(missing, "+1", "x"),
                SAMPLE_MS,
                false,
                MessageId::new("p"),
            );
            assert_invalid(res, "sms event is missing a non-empty id");
        }
        let msg = inbound_from_sms_event(
            &ev(Some("   "), "+1", "x"),
            SAMPLE_MS,
            false,
            MessageId::new("p"),
        )
        .unwrap();
        assert_eq!(msg.device_msg_id, "   ");
    }

    #[test]
    fn maps_cached_repaired_and_meta_time_without_overriding_received_at() {
        let mut e = ev(Some("d1"), "+1", "a");
        e.cached = true;
        e.meta_time = Some(DeviceMetaTime::Text("  opaque 2025-01-01?  ".to_owned()));
        let m = inbound_from_sms_event(&e, SAMPLE_MS, false, MessageId::new("p1")).unwrap();
        assert_eq!((m.device_cached, m.repaired), (true, false));
        assert_eq!(
            m.device_meta_time.as_deref(),
            Some("  opaque 2025-01-01?  ")
        );
        assert_eq!(m.received_at.timestamp_millis(), SAMPLE_MS);

        for (secs, expected) in [(1_600_000_000, "1600000000"), (0, "0"), (-42, "-42")] {
            let mut e = ev(Some("d2"), "+1", "b");
            e.meta_time = Some(DeviceMetaTime::UnixSeconds(secs));
            let m = inbound_from_sms_event(&e, SAMPLE_MS, true, MessageId::new("p2")).unwrap();
            assert_eq!((m.device_cached, m.repaired), (false, true));
            assert_eq!(m.device_meta_time.as_deref(), Some(expected));
            assert_eq!(m.received_at.timestamp_millis(), SAMPLE_MS);
        }

        let mut e = ev(Some("d3"), "+1", "c");
        e.meta_time = Some(DeviceMetaTime::Text(String::new()));
        let m = inbound_from_sms_event(&e, SAMPLE_MS, false, MessageId::new("p3")).unwrap();
        assert_eq!(m.device_meta_time.as_deref(), Some(""));
    }

    #[test]
    fn validates_received_at_ms_boundaries() {
        for ts in [0_i64, -86_400_123_i64] {
            let m =
                inbound_from_sms_event(&ev(Some("d"), "+1", "x"), ts, false, MessageId::new("p"))
                    .unwrap();
            assert_eq!(m.received_at.timestamp_millis(), ts);
        }
        for ts in [i64::MIN, i64::MAX] {
            let res =
                inbound_from_sms_event(&ev(Some("d"), "+1", "x"), ts, false, MessageId::new("p"));
            assert_invalid(res, "received_at_ms is out of range");
        }
    }
}
