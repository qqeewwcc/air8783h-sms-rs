//! Truthful capability/planning gate for the G1 Unicode multipart bridge.

use std::sync::atomic::{AtomicBool, Ordering};

use sms_core::planning::estimate_fee;
use sms_core::{Capabilities, SendError, SendPlan, SendProvider, SendQuoteParams};

/// Becomes `ready` only after an authenticated bridge status proves the local link.
/// Planning never performs I/O and never sends.
pub struct G1UnicodeProvider {
    ready: AtomicBool,
}

impl G1UnicodeProvider {
    pub fn new(authenticated_ready: bool) -> Self {
        Self {
            ready: AtomicBool::new(authenticated_ready),
        }
    }

    pub fn set_authenticated_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::Release);
    }
}

impl SendProvider for G1UnicodeProvider {
    fn capabilities(&self) -> Capabilities {
        if self.ready.load(Ordering::Acquire) {
            Capabilities {
                sms_receive: true,
                sms_tx: true,
                sms_tx_reason: None,
                delivery_report: true,
            }
        } else {
            Capabilities::receive_only()
        }
    }

    fn plan(&self, request: &SendQuoteParams) -> Result<SendPlan, SendError> {
        if !self.ready.load(Ordering::Acquire) {
            return Err(SendError::UnavailableFirmware);
        }
        Ok(estimate_fee(request.body.as_str())?.plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sms_core::{Body, Peer};
    fn quote(body: &str) -> SendQuoteParams {
        SendQuoteParams {
            peer: Peer::new("10086"),
            body: Body::new(body),
        }
    }
    #[test]
    fn unready_is_receive_only_and_refuses_planning() {
        let p = G1UnicodeProvider::new(false);
        assert!(!p.capabilities().sms_tx);
        assert_eq!(p.plan(&quote("hello")), Err(SendError::UnavailableFirmware));
        p.set_authenticated_ready(true);
        assert!(p.capabilities().sms_tx);
    }
    #[test]
    fn only_one_short_printable_ascii_part_is_advertised() {
        let p = G1UnicodeProvider::new(true);
        assert!(p.capabilities().sms_tx);
        let plan = p.plan(&quote("Air8783H self-test only.")).unwrap();
        assert_eq!(plan.parts.len(), 1);
        assert_eq!(
            plan.algorithm_version.as_deref(),
            Some(sms_core::planning::SMS_PLAN_ALGORITHM_VERSION)
        );
        assert_eq!(plan.parts[0].as_str(), "Air8783H self-test only.");
        assert!(p.plan(&quote("")).is_err());
        assert_eq!(p.plan(&quote(&"a".repeat(161))).unwrap().parts.len(), 2);
        assert_eq!(p.plan(&quote(&"中".repeat(71))).unwrap().parts.len(), 2);
        assert_eq!(p.plan(&quote("a\nb")).unwrap().parts.len(), 1);
        assert_eq!(p.plan(&quote("你好，Air8783H！")).unwrap().parts.len(), 1);
    }
}
