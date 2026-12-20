//! Lab-only real send probe for Unicode/multipart firmware validation.
//! Always sends to the device's own SIM via firmware alias `self`.
use sms_transport::g1_serial::G1Bridge;
use std::time::Duration;

fn main() -> Result<(), String> {
    let checkpoint =
        std::path::PathBuf::from(std::env::args().nth(1).ok_or("missing checkpoint path")?);
    let body = std::env::args().nth(2).ok_or("missing UTF-8 body")?;
    let tag = std::env::args()
        .nth(3)
        .unwrap_or_else(|| "v2probe".to_owned());
    let mut bridge = if checkpoint.is_file() {
        G1Bridge::resume("COM4", &checkpoint).map_err(|e| e.to_string())?
    } else {
        G1Bridge::pair_and_save("COM4", &checkpoint).map_err(|e| e.to_string())?
    };
    if body == "--status-only" {
        let (_, snapshot) = bridge
            .status(&format!("chk-{}", std::process::id()))
            .map_err(|e| e.to_string())?;
        println!(
            "status ok={} state={} detail={}",
            snapshot.ok, snapshot.state, snapshot.detail
        );
        let _ = bridge.save_checkpoint(&checkpoint);
        return Ok(());
    }
    let req = format!("{tag}-send");
    let result = bridge.confirmed_send(&req, "self", &body);
    let _ = bridge.save_checkpoint(&checkpoint);
    let (seq, response) = result.map_err(|e| e.to_string())?;
    println!(
        "send seq={seq} ok={} code={} state={} parts={} delivery={:?}",
        response.ok, response.code, response.state, response.parts, response.delivery
    );
    for i in 0..20 {
        std::thread::sleep(Duration::from_millis(700));
        let tag = format!("{tag}-s{}", i + 1);
        let result = bridge.status(&tag);
        let _ = bridge.save_checkpoint(&checkpoint);
        match result {
            Ok((_, snapshot)) => println!(
                "status seq={} delivery={:?} detail={}",
                snapshot.state, snapshot.delivery, snapshot.detail
            ),
            Err(e) => println!("status error={e}"),
        }
    }
    Ok(())
}
