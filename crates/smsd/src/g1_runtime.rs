//! Production bridge between RPC/transport helpers and the bounded G1 prototype.
//! It performs serial I/O only when explicitly called by the daemon send path.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use sms_core::{Body, Peer, SendProvider, SendQuoteParams, SendQuoteResult, SendSubmitParams};
use sms_transport::g1_flow::{create_g1_quote, validate_g1_confirmation, G1ConfirmError, G1Quote};
use sms_transport::g1_protocol::G1Response;
use sms_transport::g1_provider::G1UnicodeProvider;
use sms_transport::g1_serial::G1Bridge;
use sms_transport::g1_store::G1StoreError;

static QUOTE_COUNTER: AtomicU64 = AtomicU64::new(1);
const QUOTE_TTL_MS: i64 = 60_000;

#[derive(Debug)]
pub enum G1RuntimeError {
    Unavailable,
    InvalidRequest,
    NotFound,
    Expired,
    Mismatch,
    ConfirmationRequired,
    Transport,
}

impl From<G1ConfirmError> for G1RuntimeError {
    fn from(value: G1ConfirmError) -> Self {
        match value {
            G1ConfirmError::InvalidInput => Self::InvalidRequest,
            G1ConfirmError::ConfirmationRequired => Self::ConfirmationRequired,
            G1ConfirmError::QuoteExpired => Self::Expired,
            G1ConfirmError::QuoteMismatch => Self::Mismatch,
        }
    }
}

pub struct G1Runtime {
    bridge: G1Bridge,
    provider: G1UnicodeProvider,
    checkpoint: PathBuf,
    quotes: HashMap<String, G1Quote>,
}

impl G1Runtime {
    fn finish(
        mut bridge: G1Bridge,
        checkpoint: &Path,
        raw_token: String,
    ) -> Result<Self, G1StoreError> {
        let raw_token = raw_token.to_lowercase();
        let (_, response) = bridge
            .ping(&format!("boot-{}", std::process::id()))
            .map_err(|_| G1StoreError::Pairing)?;
        if !response.ok || response.state != "pong" {
            return Err(G1StoreError::Pairing);
        }
        let (_, snapshot) = bridge
            .status(&format!("cap-{}", std::process::id()))
            .map_err(|_| G1StoreError::Pairing)?;
        if sms_transport::g1_protocol::G1Progress::parse(&snapshot).is_none() {
            // A v1 bridge or old ASCII-only experiment is not a Unicode/multipart provider.
            return Err(G1StoreError::Pairing);
        }
        sms_transport::g1_store::save_checkpoint(
            checkpoint,
            &sms_transport::g1_store::G1Checkpoint {
                token: raw_token,
                last_seq: bridge.last_used_seq(),
            },
        )?;
        Ok(Self {
            bridge,
            provider: G1UnicodeProvider::new(true),
            checkpoint: checkpoint.to_path_buf(),
            quotes: HashMap::new(),
        })
    }

    /// Discover the authenticated VUART automatically. A saved DPAPI token is
    /// tried on every candidate port first. With no usable token (fresh PC or
    /// stale checkpoint), an unpaired bridge is paired or an explicitly paired
    /// bridge is re-provisioned with a new token, which invalidates old PCs.
    pub fn open_auto(port_hint: Option<&str>, checkpoint: &Path) -> Result<Self, G1StoreError> {
        let ports: Vec<String> = port_hint
            .map(|p| vec![p.to_owned()])
            .unwrap_or_else(sms_transport::g1_serial::g1_candidate_ports);
        if ports.is_empty() {
            return Err(G1StoreError::Pairing);
        }
        let probe = Duration::from_millis(450);
        if checkpoint.is_file() {
            if let Ok(saved) = sms_transport::g1_store::load_checkpoint(checkpoint) {
                for port in &ports {
                    if let Ok(bridge) =
                        G1Bridge::connect_timeout(port, &saved.token, saved.last_seq, probe)
                    {
                        if let Ok(runtime) = Self::finish(bridge, checkpoint, saved.token.clone()) {
                            return Ok(runtime);
                        }
                    }
                }
            }
        }
        for port in &ports {
            if let Ok((bridge, raw)) = G1Bridge::pair_fresh_timeout(port, probe) {
                if let Ok(runtime) = Self::finish(bridge, checkpoint, raw) {
                    return Ok(runtime);
                }
            }
            // Only reached when this installation has no usable DPAPI token.
            if let Ok((bridge, raw)) = G1Bridge::repair_fresh(port, probe) {
                if let Ok(runtime) = Self::finish(bridge, checkpoint, raw) {
                    return Ok(runtime);
                }
            }
        }
        Err(G1StoreError::Pairing)
    }

    pub fn capabilities(&self) -> sms_core::Capabilities {
        self.provider.capabilities()
    }

    pub fn create_quote(
        &mut self,
        peer: &Peer,
        body: &Body,
        now_ms: i64,
    ) -> Result<SendQuoteResult, G1RuntimeError> {
        self.provider
            .plan(&SendQuoteParams {
                peer: peer.clone(),
                body: body.clone(),
            })
            .map_err(|_| G1RuntimeError::InvalidRequest)?;
        // Drop expired entries so quote memory is bounded by active confirmations.
        self.quotes.retain(|_, q| now_ms < q.expires_at_ms);
        if self.quotes.len() >= 64 {
            return Err(G1RuntimeError::Unavailable);
        }
        let id = format!(
            "g1q-{}-{}",
            std::process::id(),
            QUOTE_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let quote = create_g1_quote(&id, peer.as_str(), body.as_str(), now_ms, QUOTE_TTL_MS)?;
        let result = SendQuoteResult {
            quote_id: sms_core::QuoteId::new(&quote.quote_id),
            channel: sms_core::SendChannel::UsbLocal,
            parts: quote.quoted_parts,
            encoding: Some(quote.encoding),
            notice_version: quote.notice_version,
            notice_text: quote.notice_text.clone(),
            expires_at_ms: quote.expires_at_ms,
            fingerprint: quote.fingerprint.clone(),
        };
        self.quotes.insert(id, quote);
        Ok(result)
    }

    pub fn confirm_and_take(
        &mut self,
        params: &SendSubmitParams,
        now_ms: i64,
    ) -> Result<G1Quote, G1RuntimeError> {
        let quote = self
            .quotes
            .remove(params.quote_id.as_str())
            .ok_or(G1RuntimeError::NotFound)?;
        validate_g1_confirmation(
            &quote,
            params.peer.as_str(),
            params.body.as_str(),
            params.confirmed,
            now_ms,
        )?;
        Ok(quote)
    }

    pub fn transmit(
        &mut self,
        request_id: &str,
        to: &str,
        body: &str,
    ) -> Result<(String, u64, G1Response), G1RuntimeError> {
        // Stable ASCII request id correlated with client idempotency key.
        let tag = Self::send_tag(request_id);
        let result = self.bridge.confirmed_send(&tag, to, body);
        let _ = self.bridge.save_checkpoint(&self.checkpoint);
        let (seq, response) = result.map_err(|_| G1RuntimeError::Transport)?;
        Ok((tag, seq, response))
    }

    pub fn send_tag(request_id: &str) -> String {
        format!(
            "send-{}",
            &sms_transport::sha256_hex(request_id.as_bytes())[..24]
        )
    }

    pub fn refresh_status(&mut self, tag: &str) -> Result<G1Response, G1RuntimeError> {
        let result = self.bridge.status(tag);
        let _ = self.bridge.save_checkpoint(&self.checkpoint);
        result
            .map(|(_, response)| response)
            .map_err(|_| G1RuntimeError::Transport)
    }
}
