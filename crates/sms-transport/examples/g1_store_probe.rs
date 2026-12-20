use sms_transport::g1_store::{save_checkpoint, G1Checkpoint};
fn main() {
    let path = std::path::PathBuf::from(std::env::args().nth(1).unwrap());
    let result = save_checkpoint(
        &path,
        &G1Checkpoint {
            token: "ab".repeat(32),
            last_seq: 0,
        },
    );
    println!("path={} result={result:?}", path.display());
}
