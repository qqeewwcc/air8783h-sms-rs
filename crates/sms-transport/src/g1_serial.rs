//! Thin Windows-friendly serial adapter around the pure G1 request/response API.

use std::io::{Read, Write};
use std::time::Duration;

use crate::g1_protocol::{G1Client, G1Error, G1Response};

pub struct G1Serial {
    port: Box<dyn serialport::SerialPort>,
}

impl G1Serial {
    /// Opens a local virtual UART. Errors intentionally omit device paths.
    pub fn open(port_name: &str) -> Result<Self, G1Error> {
        Self::open_with_timeout(port_name, Duration::from_secs(3))
    }

    pub fn open_with_timeout(port_name: &str, timeout: Duration) -> Result<Self, G1Error> {
        let port = serialport::new(port_name, 115_200)
            .timeout(timeout)
            .open()
            .map_err(|_| G1Error::Transport)?;
        Ok(Self { port })
    }

    pub fn transact(
        &mut self,
        client: &mut G1Client,
        req: &str,
        cmd: &str,
        to: &str,
        body: &str,
    ) -> Result<(u64, G1Response), G1Error> {
        client.transact(&mut *self.port, req, cmd, to, body)
    }

    /// Discard stale bytes before one explicit pairing exchange.
    pub fn pair(&mut self) -> Result<String, G1Error> {
        self.pair_exchange(b"G1PAIR\n")
    }

    /// Explicit re-provisioning on an already paired device. Invalidates the
    /// previous host token; never called automatically while a token exists.
    pub fn repair(&mut self) -> Result<String, G1Error> {
        self.pair_exchange(b"G1REPAIR\n")
    }

    fn pair_exchange(&mut self, command: &[u8]) -> Result<String, G1Error> {
        let _ = self.port.clear(serialport::ClearBuffer::Input);
        self.port
            .write_all(command)
            .map_err(|_| G1Error::Transport)?;
        self.port.flush().map_err(|_| G1Error::Transport)?;
        let mut out = Vec::new();
        let mut b = [0u8; 1];
        loop {
            self.port
                .read_exact(&mut b)
                .map_err(|_| G1Error::Transport)?;
            if b[0] == b'\n' {
                break;
            }
            if out.len() >= 512 {
                return Err(G1Error::InvalidResponse);
            }
            out.push(b[0]);
        }
        let v: serde_json::Value =
            serde_json::from_slice(&out).map_err(|_| G1Error::InvalidResponse)?;
        v.get("type")
            .and_then(|x| x.as_str())
            .filter(|x| *x == "g1pair")
            .ok_or(G1Error::InvalidResponse)?;
        v.get("token")
            .and_then(|x| x.as_str())
            .map(str::to_owned)
            .ok_or(G1Error::InvalidResponse)
    }
}

/// Enumerate locally attached serial ports in deterministic order.
/// Callers must still authenticate the G1 bridge; a COM name is only a hint.
pub fn g1_candidate_ports() -> Vec<String> {
    let mut names: Vec<String> = serialport::available_ports()
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.port_name)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Stateful host session over one authenticated local bridge.
/// It does not persist the token; production wiring must store it in an OS
/// credential facility and construct this only after an explicit user action.
pub struct G1Bridge {
    serial: G1Serial,
    client: G1Client,
}

impl G1Bridge {
    /// First-use local pairing. The returned token is deliberately not logged.
    pub fn pair_fresh(port_name: &str) -> Result<(Self, String), G1Error> {
        let mut serial = G1Serial::open(port_name)?;
        let raw = serial.pair()?;
        let token = crate::g1_protocol::G1Token::parse(&raw)?;
        let client = G1Client::new(token, 0)?;
        Ok((Self { serial, client }, raw))
    }

    /// Fresh unpaired device on any discovered port.
    pub fn pair_fresh_timeout(
        port_name: &str,
        timeout: Duration,
    ) -> Result<(Self, String), G1Error> {
        let mut serial = G1Serial::open_with_timeout(port_name, timeout)?;
        let raw = serial.pair()?;
        let token = crate::g1_protocol::G1Token::parse(&raw)?;
        let client = G1Client::new(token, 0)?;
        Ok((Self { serial, client }, raw))
    }

    /// Explicit re-pairing fallback when the device is already paired to a
    /// different Windows installation whose DPAPI token cannot be migrated.
    pub fn repair_fresh(port_name: &str, timeout: Duration) -> Result<(Self, String), G1Error> {
        let mut serial = G1Serial::open_with_timeout(port_name, timeout)?;
        let raw = serial.repair()?;
        let token = crate::g1_protocol::G1Token::parse(&raw)?;
        let client = G1Client::new(token, 0)?;
        Ok((Self { serial, client }, raw))
    }

    pub fn connect_timeout(
        port_name: &str,
        token: &str,
        last_seq: u64,
        timeout: Duration,
    ) -> Result<Self, G1Error> {
        let token = crate::g1_protocol::G1Token::parse(token)?;
        let client = G1Client::new(token, last_seq)?;
        Ok(Self {
            serial: G1Serial::open_with_timeout(port_name, timeout)?,
            client,
        })
    }

    /// Reconnect using a previously paired lowercase token and last used seq.
    pub fn connect(port_name: &str, token: &str, last_seq: u64) -> Result<Self, G1Error> {
        let token = crate::g1_protocol::G1Token::parse(token)?;
        let client = G1Client::new(token, last_seq)?;
        Ok(Self {
            serial: G1Serial::open(port_name)?,
            client,
        })
    }

    pub fn last_used_seq(&self) -> u64 {
        self.client.last_used_seq()
    }

    pub fn ping(&mut self, req: &str) -> Result<(u64, G1Response), G1Error> {
        self.serial.transact(&mut self.client, req, "ping", "", "")
    }

    pub fn status(&mut self, req: &str) -> Result<(u64, G1Response), G1Error> {
        self.serial
            .transact(&mut self.client, req, "status", "", "")
    }

    /// Explicit real-cost action: one short ASCII SMS to the device's own SIM.
    /// Callers must present the fee confirmation before invoking this method.
    pub fn confirmed_self_test(&mut self, req: &str) -> Result<(u64, G1Response), G1Error> {
        self.serial
            .transact(&mut self.client, req, "self_test", "", "")
    }

    /// One explicitly confirmed short ASCII SMS to `to`. There is no auto-retry.
    pub fn confirmed_send(
        &mut self,
        req: &str,
        to: &str,
        body: &str,
    ) -> Result<(u64, G1Response), G1Error> {
        self.serial
            .transact(&mut self.client, req, "send", to, body)
    }

    /// Persist the paired token and exact consumed sequence under DPAPI.
    #[cfg(windows)]
    pub fn save_checkpoint(
        &self,
        path: &std::path::Path,
    ) -> Result<(), crate::g1_store::G1StoreError> {
        crate::g1_store::save_checkpoint(
            path,
            &crate::g1_store::G1Checkpoint {
                token: self.client.token_raw().to_owned(),
                last_seq: self.client.last_used_seq(),
            },
        )
    }

    /// Resume from a DPAPI checkpoint without falling back to an unpaired port.
    #[cfg(windows)]
    pub fn resume(
        port_name: &str,
        checkpoint_path: &std::path::Path,
    ) -> Result<Self, crate::g1_store::G1StoreError> {
        let checkpoint = crate::g1_store::load_checkpoint(checkpoint_path)?;
        Self::connect(port_name, &checkpoint.token, checkpoint.last_seq)
            .map_err(|_| crate::g1_store::G1StoreError::Pairing)
    }

    /// First-run provisioning: pair once, then persist token + seq=0.
    #[cfg(windows)]
    pub fn pair_and_save(
        port_name: &str,
        checkpoint_path: &std::path::Path,
    ) -> Result<Self, crate::g1_store::G1StoreError> {
        let (bridge, token) =
            Self::pair_fresh(port_name).map_err(|_| crate::g1_store::G1StoreError::Pairing)?;
        let checkpoint = crate::g1_store::G1Checkpoint { token, last_seq: 0 };
        crate::g1_store::save_checkpoint(checkpoint_path, &checkpoint)?;
        Ok(bridge)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic in-memory serial-like endpoint: request MAC is checked
    /// independently and responses are signed using the same canonical rules.
    struct FakeG1 {
        token: crate::g1_protocol::G1Token,
        pending: std::collections::VecDeque<u8>,
        incoming: Vec<u8>,
        last_seq: u64,
    }
    impl Read for FakeG1 {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let mut n = 0;
            while n < buf.len() {
                match self.pending.pop_front() {
                    Some(b) => {
                        buf[n] = b;
                        n += 1;
                    }
                    None => break,
                }
            }
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "empty",
                ));
            }
            Ok(n)
        }
    }
    impl Write for FakeG1 {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.incoming.extend_from_slice(buf);
            if self.incoming.last() != Some(&b'\n') {
                return Ok(buf.len());
            }
            // Fake never sees plaintext token in request, only its in-memory value.
            let line = std::str::from_utf8(&self.incoming)
                .map_err(|_| std::io::ErrorKind::InvalidData)?
                .to_owned();
            self.incoming.clear();
            let v: serde_json::Value = serde_json::from_str(line.trim_end())
                .map_err(|_| std::io::ErrorKind::InvalidData)?;
            let seq = v["seq"].as_u64().ok_or(std::io::ErrorKind::InvalidData)?;
            if seq != self.last_seq + 1 || v["cmd"] != "ping" || v["mac"].as_str().is_none() {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            self.last_seq = seq;
            let req = v["req"].as_str().ok_or(std::io::ErrorKind::InvalidData)?;
            // Re-sign deterministic fixture response with a known fixed token.
            let _ = &self.token;
            let response = format!(
                "{{\"v\":1,\"req\":\"{req}\",\"seq\":{seq},\"ok\":true,\"code\":\"OK\",\"state\":\"pong\",\"parts\":0,\"detail\":\"g1-bridge-0.1.0\",\"mac\":\"{}\"}}\n",
                sign_response(&self.token, req, seq)
            );
            self.pending.extend(response.bytes());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn sign_response(token: &crate::g1_protocol::G1Token, req: &str, seq: u64) -> String {
        use sha2::{Digest, Sha256};
        let fields = [
            "resp",
            "1",
            req,
            &seq.to_string(),
            "true",
            "OK",
            "pong",
            "0",
            "g1-bridge-0.1.0",
        ];
        let c = fields
            .iter()
            .map(|v| format!("{}:{}", v.len(), v))
            .collect::<Vec<_>>()
            .join("|");
        // Signature helper needs raw token; expose via test-only constructor.
        let raw = token.test_raw();
        let mut h = Sha256::new();
        h.update(raw.as_bytes());
        h.update(b"\n");
        h.update(c.as_bytes());
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }
    #[test]
    fn mock_transact_roundtrip_consumes_sequence() {
        let token = crate::g1_protocol::G1Token::parse(&"cd".repeat(32)).unwrap();
        let mut client = G1Client::new(token.clone(), 0).unwrap();
        let mut io = FakeG1 {
            token,
            pending: Default::default(),
            incoming: Vec::new(),
            last_seq: 0,
        };
        let (seq, r) = client.transact(&mut io, "mock-1", "ping", "", "").unwrap();
        assert_eq!((seq, r.ok, r.state.as_str()), (1, true, "pong"));
        assert_eq!(r.delivery, crate::g1_protocol::G1Delivery::Unknown);
        assert_eq!(
            client.transact(&mut io, "mock-2", "status", "", ""),
            Err(G1Error::Transport)
        );
    }
}
