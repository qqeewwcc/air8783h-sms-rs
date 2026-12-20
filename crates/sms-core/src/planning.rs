//! Conservative SMS planning and fee-notice estimation for the future G1 bridge.
//!
//! This is **not** an active send path. `ReceiveOnlySendProvider` still refuses
//! all planning with `UnavailableFirmware`. The pure planner exists so quote
//! code never has to inherit the legacy "cut every 60 Unicode characters"
//! approach: it distinguishes GSM 7-bit and UCS2 capacities and never splits a
//! Unicode scalar or an extended GSM escape pair across parts.
//!
//! The GSM tables were cross-checked against a Gemini-generated independent
//! implementation. Non-GSM Unicode characters still select UCS2 for the whole
//! message; the G1 daemon additionally requires authenticated firmware support
//! before it will quote a plan.

use serde::{Deserialize, Serialize};

use crate::model::Body;
use crate::send::{
    send_notice_text, SendError, SendPlan, MAX_SEND_PARTS, MAX_SEND_UNICODE_SCALARS,
    SEND_NOTICE_VERSION,
};

/// Version tag attached to plans from this pure planner.
pub const SMS_PLAN_ALGORITHM_VERSION: &str = "gsm0338-full-ucs2-v2";

/// Encoding selected by the conservative planner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmsEncoding {
    Gsm7,
    Ucs2,
}

/// Fee-confirmation estimate derived from a read-only segmentation plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeeEstimate {
    pub encoding: SmsEncoding,
    pub quoted_parts: u32,
    pub notice_version: u32,
    pub notice_text: String,
    pub algorithm_version: String,
    pub plan: SendPlan,
}

/// Validate and trim a send draft according to the shared product limits.
/// Whitespace-only bodies are rejected; overlong bodies are never truncated.
pub fn validate_send_body(raw_body: &str) -> Result<Body, SendError> {
    let trimmed = raw_body.trim();
    if trimmed.is_empty() {
        return Err(SendError::InvalidRequest(
            "message body is empty after trimming".to_owned(),
        ));
    }
    let scalar_count = trimmed.chars().count();
    if scalar_count > MAX_SEND_UNICODE_SCALARS as usize {
        return Err(SendError::InvalidRequest(format!(
            "message body exceeds {MAX_SEND_UNICODE_SCALARS} Unicode scalars"
        )));
    }
    Ok(Body::new(trimmed))
}

fn gsm7_cost(ch: char) -> Option<u8> {
    match ch {
        // GSM 03.38 basic table, including its non-ASCII Latin/Greek entries.
        '\n'
        | '\r'
        | ' '..='?'
        | '@'..='Z'
        | '_'
        | 'a'..='z'
        | '\u{00A1}'
        | '\u{00A3}'
        | '\u{00A4}'
        | '\u{00A5}'
        | '\u{00A7}'
        | '\u{00BF}'
        | '\u{00C4}'
        | '\u{00C5}'
        | '\u{00C6}'
        | '\u{00C7}'
        | '\u{00C9}'
        | '\u{00D1}'
        | '\u{00D6}'
        | '\u{00D8}'
        | '\u{00DC}'
        | '\u{00DF}'
        | '\u{00E0}'
        | '\u{00E4}'
        | '\u{00E5}'
        | '\u{00E6}'
        | '\u{00E8}'
        | '\u{00E9}'
        | '\u{00EC}'
        | '\u{00F1}'
        | '\u{00F2}'
        | '\u{00F6}'
        | '\u{00F8}'
        | '\u{00F9}'
        | '\u{00FC}'
        | '\u{0393}'
        | '\u{0394}'
        | '\u{0398}'
        | '\u{039B}'
        | '\u{039E}'
        | '\u{03A0}'
        | '\u{03A3}'
        | '\u{03A6}'
        | '\u{03A8}'
        | '\u{03A9}' => Some(1),
        // Extension table: ESC + character, charged as two septets.
        '\u{000C}' | '^' | '{' | '}' | '\\' | '[' | '~' | ']' | '|' | '\u{20AC}' => Some(2),
        _ => None,
    }
}

/// Plan parts using conservative GSM7/UCS2 capacities. This performs no I/O
/// and never contacts a modem, broker or network.
pub fn plan_sms_body(raw_body: &str) -> Result<(SendPlan, SmsEncoding), SendError> {
    let body = validate_send_body(raw_body)?;
    let text = body.as_str();
    let gsm_ok = text.chars().all(|ch| gsm7_cost(ch).is_some());
    let (encoding, total_units, single_limit, multipart_limit) = if gsm_ok {
        let total: usize = text
            .chars()
            .map(|ch| usize::from(gsm7_cost(ch).unwrap_or(1)))
            .sum();
        (SmsEncoding::Gsm7, total, 160usize, 153usize)
    } else {
        let total: usize = text.chars().map(char::len_utf16).sum();
        (SmsEncoding::Ucs2, total, 70usize, 67usize)
    };

    let parts = if total_units <= single_limit {
        vec![Body::new(text.to_owned())]
    } else {
        let mut result = Vec::new();
        let mut current = String::new();
        let mut used = 0usize;
        for ch in text.chars() {
            let units = if encoding == SmsEncoding::Gsm7 {
                usize::from(gsm7_cost(ch).unwrap_or(1))
            } else {
                ch.len_utf16()
            };
            if !current.is_empty() && used + units > multipart_limit {
                result.push(Body::new(std::mem::take(&mut current)));
                used = 0;
            }
            current.push(ch);
            used += units;
        }
        if !current.is_empty() {
            result.push(Body::new(current));
        }
        result
    };

    let quoted_parts = u32::try_from(parts.len()).unwrap_or(u32::MAX);
    if quoted_parts == 0 || quoted_parts > MAX_SEND_PARTS {
        return Err(SendError::InvalidRequest(format!(
            "message requires {quoted_parts} parts; allowed range is 1..={MAX_SEND_PARTS}"
        )));
    }
    Ok((
        SendPlan {
            parts,
            algorithm_version: Some(SMS_PLAN_ALGORITHM_VERSION.to_owned()),
        },
        encoding,
    ))
}

/// Produce a fee notice without sending. `quoted_parts` is the conservative
/// part count; actual billing remains subject to the operator and firmware.
pub fn estimate_fee(raw_body: &str) -> Result<FeeEstimate, SendError> {
    let (plan, encoding) = plan_sms_body(raw_body)?;
    let quoted_parts = u32::try_from(plan.parts.len()).unwrap_or(u32::MAX);
    Ok(FeeEstimate {
        encoding,
        quoted_parts,
        notice_version: SEND_NOTICE_VERSION,
        notice_text: send_notice_text(quoted_parts),
        algorithm_version: SMS_PLAN_ALGORITHM_VERSION.to_owned(),
        plan,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_plan_invariants(
        raw: &str,
        expected_encoding: SmsEncoding,
        expected_chars: &[usize],
    ) -> (SendPlan, SmsEncoding) {
        let validated = validate_send_body(raw).expect("body should validate");
        let (plan, encoding) = plan_sms_body(raw).expect("plan should succeed");
        assert_eq!(encoding, expected_encoding);
        assert_eq!(
            plan.algorithm_version.as_deref(),
            Some(SMS_PLAN_ALGORITHM_VERSION)
        );
        assert_eq!(plan.parts.len(), expected_chars.len());
        for (part, &count) in plan.parts.iter().zip(expected_chars) {
            assert!(!part.as_str().is_empty());
            assert_eq!(part.as_str().chars().count(), count);
            if plan.parts.len() > 1 {
                let (units, limit): (usize, usize) = if encoding == SmsEncoding::Gsm7 {
                    let u = part
                        .as_str()
                        .chars()
                        .map(|ch| usize::from(gsm7_cost(ch).expect("gsm7")))
                        .sum();
                    (u, 153)
                } else {
                    (part.as_str().chars().map(char::len_utf16).sum(), 67)
                };
                assert!(units <= limit, "part used {units} units, limit is {limit}");
            }
        }
        let rejoined: String = plan.parts.iter().map(Body::as_str).collect();
        assert_eq!(rejoined, validated.as_str());
        (plan, encoding)
    }

    #[test]
    fn validate_send_body_trims_unicode_and_enforces_scalar_limit() {
        let raw = "\u{00A0}\u{2003}\t\r\n Hello \"world\"\nline2 😀 \u{3000}\r\n";
        assert_eq!(
            validate_send_body(raw).unwrap().as_str(),
            "Hello \"world\"\nline2 😀"
        );

        for empty in ["", " \t\r\n", "\u{00A0}\u{2003}\u{3000}"] {
            assert!(matches!(
                validate_send_body(empty),
                Err(SendError::InvalidRequest(_))
            ));
        }

        let limit = MAX_SEND_UNICODE_SCALARS as usize;
        assert_eq!(limit, 1080);
        let padded_max = format!(" \n{}\u{3000}", "a".repeat(limit));
        assert_eq!(
            validate_send_body(&padded_max)
                .unwrap()
                .as_str()
                .chars()
                .count(),
            limit
        );
        for ch in ['a', '你', '😀'] {
            let unit = ch.to_string();
            let ok = validate_send_body(&unit.repeat(limit)).unwrap();
            assert_eq!(ok.as_str().chars().count(), limit);
            assert!(matches!(
                validate_send_body(&unit.repeat(limit + 1)),
                Err(SendError::InvalidRequest(msg)) if msg.contains("1080")
            ));
        }
    }

    #[test]
    fn plan_gsm7_single_multipart_and_newline_boundaries() {
        assert_plan_invariants(&"a".repeat(160), SmsEncoding::Gsm7, &[160]);
        assert_plan_invariants(&"a".repeat(161), SmsEncoding::Gsm7, &[153, 8]);
        assert_plan_invariants(&"a".repeat(306), SmsEncoding::Gsm7, &[153, 153]);
        assert_plan_invariants(&"a".repeat(307), SmsEncoding::Gsm7, &[153, 153, 1]);

        assert_plan_invariants(
            &format!("{}\r\nb", "a".repeat(157)),
            SmsEncoding::Gsm7,
            &[160],
        );
        assert_plan_invariants(
            &format!("{}\r\nb", "a".repeat(158)),
            SmsEncoding::Gsm7,
            &[153, 8],
        );
        let split = format!("{}\r\n{}", "a".repeat(152), "b".repeat(7));
        let (plan, _) = assert_plan_invariants(&split, SmsEncoding::Gsm7, &[153, 8]);
        assert!(plan.parts[0].as_str().ends_with('\r'));
        assert!(plan.parts[1].as_str().starts_with('\n'));
    }

    #[test]
    fn plan_gsm7_extension_chars_cost_two_and_never_split() {
        let ext = "^{}\\[~]|";
        assert_eq!(ext.chars().count(), 8);
        assert_plan_invariants(
            &format!("{}{ext}", "a".repeat(144)),
            SmsEncoding::Gsm7,
            &[152],
        );
        let (plan, _) = assert_plan_invariants(
            &format!("{}{ext}", "a".repeat(145)),
            SmsEncoding::Gsm7,
            &[149, 4],
        );
        assert!(plan.parts[0].as_str().ends_with('\\'));
        assert_eq!(plan.parts[1].as_str(), "[~]|");

        for ch in ext.chars() {
            let raw = format!("{}{ch}{}", "a".repeat(152), "b".repeat(7));
            let (plan, _) = assert_plan_invariants(&raw, SmsEncoding::Gsm7, &[152, 8]);
            assert!(plan.parts[0].as_str().chars().all(|c| c == 'a'));
            assert!(plan.parts[1].as_str().starts_with(ch));
        }
        let fit = format!("{} ^{}", "a".repeat(150), "b".repeat(8));
        let (plan, _) = assert_plan_invariants(&fit, SmsEncoding::Gsm7, &[152, 8]);
        assert!(plan.parts[0].as_str().ends_with('^'));
    }

    #[test]
    fn plan_ucs2_boundaries_surrogate_pairs_and_conservative_non_ascii() {
        assert_plan_invariants(&"你".repeat(70), SmsEncoding::Ucs2, &[70]);
        assert_plan_invariants(&"你".repeat(71), SmsEncoding::Ucs2, &[67, 4]);
        assert_plan_invariants(&"你".repeat(134), SmsEncoding::Ucs2, &[67, 67]);
        assert_plan_invariants(&"你".repeat(135), SmsEncoding::Ucs2, &[67, 67, 1]);

        assert_plan_invariants(&"😀".repeat(35), SmsEncoding::Ucs2, &[35]);
        assert_plan_invariants(&"😀".repeat(36), SmsEncoding::Ucs2, &[33, 3]);
        let straddle = format!("{}😀bbb", "a".repeat(66));
        let (plan, _) = assert_plan_invariants(&straddle, SmsEncoding::Ucs2, &[66, 4]);
        assert_eq!(plan.parts[1].as_str(), "😀bbb");

        // Non-ASCII characters in the GSM default table remain GSM7.
        assert_plan_invariants(&"£".repeat(160), SmsEncoding::Gsm7, &[160]);
        assert_plan_invariants(&"é".repeat(161), SmsEncoding::Gsm7, &[153, 8]);
        assert_plan_invariants(&"€".repeat(80), SmsEncoding::Gsm7, &[80]);
        assert_plan_invariants(&"€".repeat(81), SmsEncoding::Gsm7, &[76, 5]);
        // Characters outside the GSM tables switch the entire message to UCS2.
        assert_plan_invariants(&"ç".repeat(70), SmsEncoding::Ucs2, &[70]);
        assert_plan_invariants(&format!("{}ç", "a".repeat(69)), SmsEncoding::Ucs2, &[70]);
    }

    #[test]
    fn plan_max_reachable_parts_under_scalar_cap() {
        let limit = MAX_SEND_UNICODE_SCALARS as usize;
        let mut ucs2_expected = vec![33; 32];
        ucs2_expected.push(24);
        let (ucs2_plan, _) =
            assert_plan_invariants(&"😀".repeat(limit), SmsEncoding::Ucs2, &ucs2_expected);
        assert!(ucs2_plan.parts.len() <= MAX_SEND_PARTS as usize);

        let mut gsm_expected = vec![76; 14];
        gsm_expected.push(16);
        let (gsm_plan, _) =
            assert_plan_invariants(&"^".repeat(limit), SmsEncoding::Gsm7, &gsm_expected);
        assert!(gsm_plan.parts.len() <= MAX_SEND_PARTS as usize);
    }

    #[test]
    fn estimate_fee_matches_plan_and_propagates_errors() {
        let ucs2_raw = format!(" {} ", "你".repeat(71));
        let cases = [
            ("  hello world  ", SmsEncoding::Gsm7, 1u32),
            (ucs2_raw.as_str(), SmsEncoding::Ucs2, 2u32),
        ];
        for (raw, expected_encoding, expected_parts) in cases {
            let (expected_plan, plan_encoding) = plan_sms_body(raw).unwrap();
            let estimate = estimate_fee(raw).unwrap();
            assert_eq!(estimate, estimate_fee(raw).unwrap());
            assert_eq!(estimate.encoding, expected_encoding);
            assert_eq!(estimate.encoding, plan_encoding);
            assert_eq!(estimate.quoted_parts, expected_parts);
            assert_eq!(estimate.notice_version, SEND_NOTICE_VERSION);
            assert_eq!(estimate.notice_text, send_notice_text(expected_parts));
            assert_eq!(estimate.algorithm_version, SMS_PLAN_ALGORITHM_VERSION);
            assert_eq!(estimate.plan, expected_plan);
        }
        assert!(matches!(
            estimate_fee("   "),
            Err(SendError::InvalidRequest(_))
        ));
        let over = "a".repeat(MAX_SEND_UNICODE_SCALARS as usize + 1);
        assert!(matches!(
            estimate_fee(&over),
            Err(SendError::InvalidRequest(_))
        ));
    }
}
