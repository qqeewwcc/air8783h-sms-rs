//! Small pure-Rust SHA-256 implementation for bundled CLI integrity checks.
//!
//! The project toolchain has no C compiler/dlltool, so integrity verification
//! deliberately avoids external crates. This is a standard FIPS 180-4 SHA-256
//! and is covered by known-answer tests below.

use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use crate::TransportError;

/// Upper bound for CLI integrity hashing (64 MiB; covers 7,776,112-byte luatos-cli.exe).
const MAX_HASH_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Bounded retry count for `ErrorKind::Interrupted` during reads.
const MAX_INTERRUPTED_RETRIES: usize = 8;

/// SHA-256 of the approved `luatos-cli.exe` (version 1.12.0, 7,776,112 bytes).
pub const BUNDLED_LUATOS_CLI_SHA256: &str =
    "029b14347ccfdb871ac75491491f5a5d4294f8440904f985901105035c9d2e89";

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: H0,
            buffer: [0; 64],
            buffer_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (index, word) in w.iter_mut().take(16).enumerate() {
            let offset = index * 4;
            *word = u32::from_be_bytes([
                block[offset],
                block[offset + 1],
                block[offset + 2],
                block[offset + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(choice)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(majority);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                Self::compress(&mut self.state, &block);
                self.buffer_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.state, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;
        if self.buffer_len > 56 {
            for byte in &mut self.buffer[self.buffer_len..64] {
                *byte = 0;
            }
            let block = self.buffer;
            Self::compress(&mut self.state, &block);
            self.buffer_len = 0;
        }
        for byte in &mut self.buffer[self.buffer_len..56] {
            *byte = 0;
        }
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        Self::compress(&mut self.state, &block);

        let mut digest = [0u8; 32];
        for (index, word) in self.state.iter().enumerate() {
            digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        digest
    }
}

/// Compute SHA-256 over a byte slice.
#[must_use]
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize()
}

/// Lower-case hexadecimal SHA-256 of a byte slice.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    to_hex(&sha256_bytes(data))
}

fn map_fs_err(context: &str, error: std::io::Error) -> TransportError {
    let detail = format!("{context}: {}", error.kind());
    match error.kind() {
        ErrorKind::NotFound => TransportError::CliMissing(detail),
        _ => TransportError::Io(detail),
    }
}

fn parse_expected_sha256(expected: &str) -> Result<[u8; 32], TransportError> {
    let cleaned = expected.strip_prefix('\u{feff}').unwrap_or(expected).trim();
    if cleaned.len() != 64 || !cleaned.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(TransportError::CliIntegrity(
            "expected SHA-256 must be 64 hex digits".to_owned(),
        ));
    }
    let mut out = [0u8; 32];
    let bytes = cleaned.as_bytes();
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = (bytes[i * 2] as char).to_digit(16).unwrap() as u8;
        let lo = (bytes[i * 2 + 1] as char).to_digit(16).unwrap() as u8;
        *slot = (hi << 4) | lo;
    }
    Ok(out)
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Lower-case hexadecimal SHA-256 of a file, streamed in bounded chunks.
pub fn sha256_file(path: &Path) -> Result<String, TransportError> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| map_fs_err("unable to stat CLI", e))?;
    if !meta.file_type().is_file() {
        return Err(TransportError::CliIntegrity(format!(
            "CLI path is not a regular file: {}",
            path.display()
        )));
    }
    if meta.len() > MAX_HASH_FILE_BYTES {
        return Err(TransportError::CliIntegrity(format!(
            "CLI exceeds max hash size ({} bytes)",
            meta.len()
        )));
    }
    let mut file = File::open(path).map_err(|e| map_fs_err("unable to open CLI", e))?;
    let mut hasher = Sha256::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    let mut retries: usize = 0;
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                retries = 0;
                total = total.saturating_add(n as u64);
                if total > MAX_HASH_FILE_BYTES {
                    return Err(TransportError::CliIntegrity(
                        "CLI grew past max hash size".to_owned(),
                    ));
                }
                hasher.update(&chunk[..n]);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted && retries < MAX_INTERRUPTED_RETRIES => {
                retries += 1;
            }
            Err(e) => return Err(map_fs_err("CLI hash read failed", e)),
        }
    }
    Ok(to_hex(&hasher.finalize()))
}

/// Verify `path` against `expected_sha256` (hex, case-insensitive).
/// `None` explicitly disables the check for diagnostic/test configurations.
pub fn verify_file_sha256(
    path: &Path,
    expected_sha256: Option<&str>,
) -> Result<(), TransportError> {
    let Some(expected) = expected_sha256 else {
        return Ok(());
    };
    let expected_bytes = parse_expected_sha256(expected)?;
    let actual = sha256_file(path)?;
    let actual_bytes = parse_expected_sha256(&actual)?;
    if ct_eq_32(&actual_bytes, &expected_bytes) {
        Ok(())
    } else {
        let exp_hex = to_hex(&expected_bytes);
        Err(TransportError::CliIntegrity(format!(
            "SHA-256 mismatch (expected {exp_hex}, got {actual})"
        )))
    }
}

fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(DIGITS[usize::from(byte >> 4)]));
        output.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    output
}

/// Compute SHA-256 over multiple byte slices without allocating a combined buffer.
#[must_use]
pub fn sha256_parts(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    to_hex(&hasher.finalize())
}

/// Write a small diagnostic helper: streamed hash for tests.
#[allow(dead_code)]
fn write_all(mut file: File, data: &[u8]) -> std::io::Result<()> {
    file.write_all(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let million_a = vec![b'a'; 1_000_000];
        assert_eq!(
            sha256_hex(&million_a),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn sha256_parts_matches_concatenation() {
        assert_eq!(sha256_parts(&[b"ab", b"c"]), sha256_hex(b"abc"));
    }

    #[test]
    fn verify_file_hash_configurable() {
        let dir = std::env::temp_dir().join(format!("sms-transport-hash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.bin");
        std::fs::write(&path, b"abc").unwrap();
        assert!(verify_file_sha256(&path, None).is_ok());
        let valid = "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD";
        assert!(verify_file_sha256(&path, Some(valid)).is_ok());
        assert!(verify_file_sha256(&path, Some(&format!("\u{feff} {valid}\n"))).is_ok());
        assert!(matches!(
            verify_file_sha256(&path, Some("00")),
            Err(TransportError::CliIntegrity(_))
        ));
        assert!(matches!(
            verify_file_sha256(&dir.join("never-opened.bin"), Some("zz")),
            Err(TransportError::CliIntegrity(_))
        ));
        assert!(matches!(
            verify_file_sha256(&dir, Some(valid)),
            Err(TransportError::CliIntegrity(_))
        ));
        let missing = dir.join("missing.bin");
        assert!(matches!(
            verify_file_sha256(&missing, Some(valid)),
            Err(TransportError::CliMissing(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
