//! Pure, fee-aware quote/confirm gate for the bounded G1 single-ASCII prototype.
//! No I/O and no transmission happen here.

use sha2::{Digest, Sha256};
use sms_core::planning::{estimate_fee, SmsEncoding, SMS_PLAN_ALGORITHM_VERSION};
use sms_core::{send_notice_text, validate_send_body, SEND_NOTICE_VERSION};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct G1Quote {
    pub quote_id: String,
    pub peer: String,
    pub body: String,
    pub quoted_parts: u32,
    pub encoding: SmsEncoding,
    pub parts: Vec<sms_core::Body>,
    pub notice_version: u32,
    pub notice_text: String,
    pub algorithm_version: String,
    pub fingerprint: String,
    pub expires_at_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum G1ConfirmError {
    InvalidInput,
    ConfirmationRequired,
    QuoteExpired,
    QuoteMismatch,
}

fn field(h: &mut Sha256, value: &str) {
    h.update((value.len() as u64).to_be_bytes());
    h.update(value.as_bytes());
}

fn fingerprint(peer: &str, body: &str, parts: u32, encoding: SmsEncoding) -> String {
    let mut h = Sha256::new();
    let parts = parts.to_string();
    let encoding = match encoding {
        SmsEncoding::Gsm7 => "gsm7",
        SmsEncoding::Ucs2 => "ucs2",
    };
    for v in [
        "air8783h-g1-quote-v2",
        peer,
        body,
        &parts,
        encoding,
        "usb_local",
        "1",
        SMS_PLAN_ALGORITHM_VERSION,
    ] {
        field(&mut h, v);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Produce an explicit GSM7/UCS2 multipart fee estimate. A quote is not permission to send.
pub fn create_g1_quote(
    quote_id: &str,
    peer: &str,
    body: &str,
    now_ms: i64,
    ttl_ms: i64,
) -> Result<G1Quote, G1ConfirmError> {
    if quote_id.is_empty()
        || quote_id.len() > 64
        || peer.is_empty()
        || peer.len() > 64
        || ttl_ms <= 0
    {
        return Err(G1ConfirmError::InvalidInput);
    }
    let body = validate_send_body(body).map_err(|_| G1ConfirmError::InvalidInput)?;
    let estimate = estimate_fee(body.as_str()).map_err(|_| G1ConfirmError::InvalidInput)?;
    let expires_at_ms = now_ms
        .checked_add(ttl_ms)
        .ok_or(G1ConfirmError::InvalidInput)?;
    Ok(G1Quote {
        quote_id: quote_id.to_owned(),
        peer: peer.to_owned(),
        body: body.as_str().to_owned(),
        quoted_parts: estimate.quoted_parts,
        encoding: estimate.encoding,
        parts: estimate.plan.parts,
        notice_version: SEND_NOTICE_VERSION,
        notice_text: send_notice_text(estimate.quoted_parts),
        algorithm_version: SMS_PLAN_ALGORITHM_VERSION.to_owned(),
        fingerprint: fingerprint(
            peer,
            body.as_str(),
            estimate.quoted_parts,
            estimate.encoding,
        ),
        expires_at_ms,
    })
}

/// Final gate before the daemon may persist a confirmed job. Strictly requires
/// `confirmed == true`, unexpired quote, and unchanged peer/body.
pub fn validate_g1_confirmation(
    quote: &G1Quote,
    peer: &str,
    body: &str,
    confirmed: bool,
    now_ms: i64,
) -> Result<(), G1ConfirmError> {
    if !confirmed {
        return Err(G1ConfirmError::ConfirmationRequired);
    }
    if now_ms >= quote.expires_at_ms {
        return Err(G1ConfirmError::QuoteExpired);
    }
    let normalized = validate_send_body(body).map_err(|_| G1ConfirmError::InvalidInput)?;
    if peer != quote.peer
        || normalized.as_str() != quote.body
        || fingerprint(
            peer,
            normalized.as_str(),
            quote.quoted_parts,
            quote.encoding,
        ) != quote.fingerprint
    {
        return Err(G1ConfirmError::QuoteMismatch);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quote_requires_explicit_confirm_and_exact_unexpired_content() {
        let q = create_g1_quote("q1", "+10086", "Air8783H G1 test", 1_000, 30_000).unwrap();
        assert_eq!(q.quoted_parts, 1);
        assert!(q.notice_text.contains("预计 1 条"));
        assert_eq!(
            validate_g1_confirmation(&q, "+10086", "Air8783H G1 test", false, 2_000),
            Err(G1ConfirmError::ConfirmationRequired)
        );
        assert_eq!(
            validate_g1_confirmation(&q, "+10086", "changed", true, 2_000),
            Err(G1ConfirmError::QuoteMismatch)
        );
        assert_eq!(
            validate_g1_confirmation(&q, "+10086", "Air8783H G1 test", true, 31_000),
            Err(G1ConfirmError::QuoteExpired)
        );
        assert_eq!(
            validate_g1_confirmation(&q, "+10086", "Air8783H G1 test", true, 2_000),
            Ok(())
        );
    }
    #[test]
    fn quote_rejects_unsupported_content_and_bad_ttl() {
        for body in ["", "   ", &"你".repeat(1081)] {
            assert_eq!(
                create_g1_quote("q", "10086", body, 0, 1000),
                Err(G1ConfirmError::InvalidInput)
            );
        }
        assert_eq!(
            create_g1_quote("q", "10086", "ok", 0, 0),
            Err(G1ConfirmError::InvalidInput)
        );
        assert_eq!(
            create_g1_quote("q", "10086", "ok", i64::MAX, 1),
            Err(G1ConfirmError::InvalidInput)
        );
        let a = create_g1_quote("q1", "10086", "ok", 0, 1000).unwrap();
        let b = create_g1_quote("q2", "10086", "ok", 0, 1000).unwrap();
        assert_eq!(a.fingerprint, b.fingerprint);
        let zh = create_g1_quote("q", "10086", "你好Air8783H", 0, 1000).unwrap();
        assert_eq!(zh.encoding, SmsEncoding::Ucs2);
        assert_eq!(zh.quoted_parts, 1);
        let long = create_g1_quote("q", "10086", &"你".repeat(71), 0, 1000).unwrap();
        assert_eq!(long.quoted_parts, 2);
        assert!(long.notice_text.contains("预计 2 条"));
        let multiline = create_g1_quote("q", "10086", "a\nb", 0, 1000).unwrap();
        assert_eq!(multiline.encoding, SmsEncoding::Gsm7);
        assert_ne!(
            a.fingerprint,
            create_g1_quote("q", "10010", "ok", 0, 1000)
                .unwrap()
                .fingerprint
        );
    }
}
