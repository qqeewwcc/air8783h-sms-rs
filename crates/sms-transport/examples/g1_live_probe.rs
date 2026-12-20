//! Manual hardware smoke test for the authenticated G1 local bridge.
//! Issues only pairing, ping and status. It never calls self_test or send.
use sms_transport::g1_serial::G1Bridge;

fn main() -> Result<(), String> {
    let port = std::env::var("G1_PORT").unwrap_or_else(|_| "COM4".to_owned());
    let checkpoint =
        std::env::temp_dir().join(format!("air8783h-g1-live-{}.bin", std::process::id()));
    let result = (|| -> Result<(), String> {
        // Fresh pairing is persisted together with sequence zero under DPAPI.
        let mut bridge = G1Bridge::pair_and_save(&port, &checkpoint).map_err(|e| e.to_string())?;
        let (seq, pong) = bridge.ping("rust-live-ping").map_err(|e| e.to_string())?;
        println!(
            "ping seq={seq} ok={} state={} code={}",
            pong.ok, pong.state, pong.code
        );
        if !pong.ok || pong.state != "pong" || seq != 1 {
            return Err("ping rejected".to_owned());
        }
        bridge
            .save_checkpoint(&checkpoint)
            .map_err(|e| e.to_string())?;
        drop(bridge);
        // A fresh process-like object resumes token + consumed sequence from DPAPI.
        let mut bridge = G1Bridge::resume(&port, &checkpoint).map_err(|e| e.to_string())?;
        if bridge.last_used_seq() != 1 {
            return Err("sequence checkpoint mismatch".to_owned());
        }
        let (seq, status) = bridge
            .status("rust-live-status")
            .map_err(|e| e.to_string())?;
        println!(
            "status seq={seq} ok={} state={} delivery={:?}",
            status.ok, status.state, status.delivery
        );
        if !status.ok || status.state != "ready" || seq != 2 {
            return Err("status rejected".to_owned());
        }
        bridge
            .save_checkpoint(&checkpoint)
            .map_err(|e| e.to_string())?;
        drop(bridge);
        let again = G1Bridge::resume(&port, &checkpoint).map_err(|e| e.to_string())?;
        if again.last_used_seq() != 2 {
            return Err("second checkpoint mismatch".to_owned());
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&checkpoint);
    result
}
