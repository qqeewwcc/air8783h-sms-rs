//! Pure mapping from authenticated G1 evidence to durable job statuses.

use sms_core::{JobStatus, PartStatus};

use crate::g1_protocol::{G1Delivery, G1Progress, G1Response};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct G1PartOutcome {
    pub part_no: u32,
    pub status: PartStatus,
    pub device_msg_ref: Option<i64>,
    pub error_code: Option<String>,
}

/// Aggregate + per-part target derived from a signed v2 progress snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct G1ProgressOutcome {
    pub job_status: JobStatus,
    pub error_code: Option<String>,
    pub parts: Vec<G1PartOutcome>,
}

/// Reconcile observed durable modem events against the parts planned and
/// confirmed by the user. Only the complete expected report set can become
/// terminal Delivered/Failed/PartialFailed. Missing reports stay Submitted.
pub fn progress_outcome(progress: &G1Progress, expected_parts: u32) -> Option<G1ProgressOutcome> {
    if expected_parts == 0
        || expected_parts > 64
        || progress.reports.len() > expected_parts as usize
    {
        return None;
    }
    for (i, report) in progress.reports.iter().enumerate() {
        if report.msg_ref > 255
            || progress.reports[..i]
                .iter()
                .any(|r| r.msg_ref == report.msg_ref)
        {
            return None;
        }
    }
    let sent_ok = progress.sent_ok?;
    if !sent_ok {
        let code = format!("G1_SENT_{}", progress.sent_error_code.unwrap_or(0).max(0));
        return Some(G1ProgressOutcome {
            job_status: JobStatus::Failed,
            error_code: Some(code.clone()),
            parts: (1..=expected_parts)
                .map(|part_no| G1PartOutcome {
                    part_no,
                    status: PartStatus::Failed,
                    device_msg_ref: None,
                    error_code: Some(code.clone()),
                })
                .collect(),
        });
    }
    // Modem reports can arrive out of order. The reference numbers are assigned
    // monotonically to cascaded parts, so sort them before mapping to part_no.
    let mut ordered = progress.reports.clone();
    ordered.sort_by_key(|r| r.msg_ref);
    let mut parts = Vec::with_capacity(expected_parts as usize);
    for index in 0..expected_parts {
        let part_no = index + 1;
        if let Some(report) = ordered.get(index as usize) {
            if report.status == 0 {
                parts.push(G1PartOutcome {
                    part_no,
                    status: PartStatus::Delivered,
                    device_msg_ref: Some(i64::from(report.msg_ref)),
                    error_code: None,
                });
            } else {
                let code = if report.status < 0 {
                    format!("REPORT_NEG_{}", -report.status)
                } else {
                    format!("REPORT_{}", report.status)
                };
                parts.push(G1PartOutcome {
                    part_no,
                    status: PartStatus::Failed,
                    device_msg_ref: Some(i64::from(report.msg_ref)),
                    error_code: Some(code),
                });
            }
        } else {
            parts.push(G1PartOutcome {
                part_no,
                status: PartStatus::Submitted,
                device_msg_ref: None,
                error_code: None,
            });
        }
    }
    let complete = progress.reports.len() == expected_parts as usize;
    let delivered = parts
        .iter()
        .filter(|p| p.status == PartStatus::Delivered)
        .count();
    let failed = parts
        .iter()
        .filter(|p| p.status == PartStatus::Failed)
        .count();
    let job_status = if complete && delivered == parts.len() {
        JobStatus::Delivered
    } else if complete && failed == parts.len() {
        JobStatus::Failed
    } else if complete {
        JobStatus::PartialFailed
    } else {
        JobStatus::Submitted
    };
    Some(G1ProgressOutcome {
        job_status,
        error_code: None,
        parts,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct G1Settlement {
    pub job_status: JobStatus,
    pub part_status: PartStatus,
    pub device_msg_ref: Option<i64>,
    pub error_code: Option<String>,
}

fn event_objects(detail: &str) -> Option<(Option<&str>, Option<&str>)> {
    let (_, tail) = detail.split_once(';')?;
    let (mut sent, mut report) = (None, None);
    for part in tail.split(';') {
        if let Some(v) = part.strip_prefix("sent=") {
            if v != "none" {
                sent = Some(v);
            }
        } else if let Some(v) = part.strip_prefix("report=") {
            if v != "none" {
                report = Some(v);
            }
        }
    }
    Some((sent, report))
}

fn msg_ref(sent: Option<&str>, report: Option<&str>) -> Option<i64> {
    for raw in [sent, report].into_iter().flatten() {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) {
            if let Some(n) = v.get("msg_ref").and_then(serde_json::Value::as_i64) {
                if (0..=255).contains(&n) {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// Map only provable outcomes. Ping/status without evidence returns `None`.
/// Callers persist the result through the guarded storage API; no I/O here.
pub fn settlement_from_response(response: &G1Response) -> Option<G1Settlement> {
    let (sent, report) = event_objects(&response.detail).unwrap_or((None, None));
    let reference = msg_ref(sent, report);
    let result = match response.delivery {
        G1Delivery::Accepted if response.ok && response.state == "accepted" => G1Settlement {
            job_status: JobStatus::DeviceAccepted,
            part_status: PartStatus::DeviceAccepted,
            device_msg_ref: reference,
            error_code: None,
        },
        G1Delivery::Submitted if response.ok => G1Settlement {
            job_status: JobStatus::Submitted,
            part_status: PartStatus::Submitted,
            device_msg_ref: reference,
            error_code: None,
        },
        G1Delivery::Delivered if response.ok => G1Settlement {
            job_status: JobStatus::Delivered,
            part_status: PartStatus::Delivered,
            device_msg_ref: reference,
            error_code: None,
        },
        G1Delivery::Failed => G1Settlement {
            job_status: JobStatus::Failed,
            part_status: PartStatus::Failed,
            device_msg_ref: reference,
            error_code: Some(if response.code.is_empty() {
                "G1_FAILED".to_owned()
            } else {
                response.code.clone()
            }),
        },
        G1Delivery::Unknown if response.state == "failed" => G1Settlement {
            job_status: JobStatus::Unknown,
            part_status: PartStatus::Unknown,
            device_msg_ref: reference,
            error_code: Some(if response.code.is_empty() {
                "G1_UNKNOWN".to_owned()
            } else {
                response.code.clone()
            }),
        },
        _ => return None,
    };
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::g1_protocol::G1Report;
    fn response(
        ok: bool,
        code: &str,
        state: &str,
        delivery: G1Delivery,
        detail: &str,
    ) -> G1Response {
        G1Response {
            ok,
            code: code.to_owned(),
            state: state.to_owned(),
            parts: 1,
            detail: detail.to_owned(),
            delivery,
        }
    }
    #[test]
    fn evidence_maps_to_distinct_job_and_part_states() {
        let accepted = response(
            true,
            "OK",
            "accepted",
            G1Delivery::Accepted,
            "v;sent=none;report=none",
        );
        let a = settlement_from_response(&accepted).unwrap();
        assert_eq!(
            (a.job_status, a.part_status, a.device_msg_ref),
            (JobStatus::DeviceAccepted, PartStatus::DeviceAccepted, None)
        );
        let sent = response(
            true,
            "OK",
            "accepted",
            G1Delivery::Submitted,
            r#"v;sent={"result":true,"msg_ref":49};report=none"#,
        );
        let b = settlement_from_response(&sent).unwrap();
        assert_eq!(
            (b.job_status, b.part_status, b.device_msg_ref),
            (JobStatus::Submitted, PartStatus::Submitted, Some(49))
        );
        let delivered = response(
            true,
            "OK",
            "ready",
            G1Delivery::Delivered,
            r#"v;sent={"result":true,"msg_ref":49};report={"msg_ref":49,"status":0}"#,
        );
        let c = settlement_from_response(&delivered).unwrap();
        assert_eq!(
            (c.job_status, c.part_status, c.device_msg_ref, c.error_code),
            (JobStatus::Delivered, PartStatus::Delivered, Some(49), None)
        );
        let failed = response(false, "SEND_REJECTED", "failed", G1Delivery::Failed, "");
        let d = settlement_from_response(&failed).unwrap();
        assert_eq!(
            (d.job_status, d.part_status, d.error_code.as_deref()),
            (JobStatus::Failed, PartStatus::Failed, Some("SEND_REJECTED"))
        );
        assert!(settlement_from_response(&response(
            true,
            "OK",
            "pong",
            G1Delivery::Unknown,
            "v;sent=none;report=none"
        ))
        .is_none());
        assert!(settlement_from_response(&response(
            false,
            "BAD_AUTH",
            "rejected",
            G1Delivery::Unknown,
            ""
        ))
        .is_none());
    }
    #[test]
    fn out_of_range_reference_is_not_forwarded() {
        let r = response(
            true,
            "OK",
            "accepted",
            G1Delivery::Submitted,
            r#"v;sent={"result":true,"msg_ref":300};report=none"#,
        );
        assert_eq!(settlement_from_response(&r).unwrap().device_msg_ref, None);
    }

    #[test]
    fn multipart_progress_requires_every_expected_report_for_delivery() {
        let mut progress = G1Progress {
            job: Some("j".to_owned()),
            event_seq: 3,
            sent_ok: None,
            sent_msg_ref: None,
            sent_error_code: None,
            reports: vec![],
        };
        assert_eq!(progress_outcome(&progress, 2), None);
        progress.sent_ok = Some(true);
        progress.sent_msg_ref = Some(53);
        let submitted = progress_outcome(&progress, 2).unwrap();
        assert_eq!(submitted.job_status, JobStatus::Submitted);
        assert_eq!(
            submitted.parts.iter().map(|p| p.status).collect::<Vec<_>>(),
            vec![PartStatus::Submitted, PartStatus::Submitted]
        );
        progress.reports.push(G1Report {
            msg_ref: 52,
            status: 0,
        });
        let one = progress_outcome(&progress, 2).unwrap();
        assert_eq!(one.job_status, JobStatus::Submitted); // one real delivery is not the whole job
        assert_eq!(
            (one.parts[0].status.clone(), one.parts[0].device_msg_ref),
            (PartStatus::Delivered, Some(52))
        );
        assert_eq!(one.parts[1].status, PartStatus::Submitted);
        progress.reports.push(G1Report {
            msg_ref: 53,
            status: 0,
        });
        let all = progress_outcome(&progress, 2).unwrap();
        assert_eq!(all.job_status, JobStatus::Delivered);
        assert!(all.parts.iter().all(|p| p.status == PartStatus::Delivered));
        progress.reports.reverse();
        let reversed = progress_outcome(&progress, 2).unwrap();
        assert_eq!(reversed.parts[0].device_msg_ref, Some(52));
        assert_eq!(reversed.parts[1].device_msg_ref, Some(53));
        progress.reports.reverse();
        progress.reports[1].status = 32;
        let partial = progress_outcome(&progress, 2).unwrap();
        assert_eq!(partial.job_status, JobStatus::PartialFailed);
        assert_eq!(partial.parts[1].error_code.as_deref(), Some("REPORT_32"));
        assert_eq!(partial.parts[1].device_msg_ref, Some(53));
        progress.sent_ok = Some(false);
        progress.sent_error_code = Some(7);
        let failed = progress_outcome(&progress, 2).unwrap();
        assert_eq!(
            (failed.job_status, failed.error_code.as_deref()),
            (JobStatus::Failed, Some("G1_SENT_7"))
        );
        // Malformed duplicates, excess reports and invalid expected count are rejected.
        progress.sent_ok = Some(true);
        progress.reports[1].msg_ref = 52;
        assert_eq!(progress_outcome(&progress, 2), None);
        assert_eq!(progress_outcome(&progress, 0), None);
        assert_eq!(progress_outcome(&progress, 1), None);
    }
}
