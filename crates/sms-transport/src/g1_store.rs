//! Windows DPAPI (current-user scope) storage for the G1 pairing token.
#![allow(unsafe_code)]

use std::fs;
use std::path::Path;

use crate::g1_protocol::G1Token;

#[derive(Debug)]
pub enum G1StoreError {
    Crypto,
    Io,
    InvalidToken,
    Pairing,
}
impl std::fmt::Display for G1StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Crypto => "G1 token protection failed",
            Self::Io => "G1 token storage failed",
            Self::InvalidToken => "stored G1 token is invalid",
            Self::Pairing => "G1 local bridge pairing/connection failed",
        })
    }
}
impl std::error::Error for G1StoreError {}

const UI_FORBIDDEN: u32 = 0x01;

fn protect(plain: &[u8]) -> Result<Vec<u8>, G1StoreError> {
    use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CRYPT_INTEGER_BLOB};
    let len = u32::try_from(plain.len()).map_err(|_| G1StoreError::Crypto)?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: len,
        pbData: plain.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: input points to `plain` for the call; output is zeroed and freed below.
    let ok = unsafe {
        CryptProtectData(
            &input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 || output.pbData.is_null() {
        return Err(G1StoreError::Crypto);
    }
    // SAFETY: successful DPAPI call returns a LocalAlloc buffer of output.cbData bytes.
    let bytes =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    unsafe { windows_sys::Win32::Foundation::LocalFree(output.pbData as *mut core::ffi::c_void) };
    Ok(bytes)
}

fn unprotect(cipher: &[u8]) -> Result<Vec<u8>, G1StoreError> {
    use windows_sys::Win32::Security::Cryptography::{CryptUnprotectData, CRYPT_INTEGER_BLOB};
    let len = u32::try_from(cipher.len()).map_err(|_| G1StoreError::Crypto)?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: len,
        pbData: cipher.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: input points to `cipher` for the call; output is zeroed and freed below.
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 || output.pbData.is_null() {
        return Err(G1StoreError::Crypto);
    }
    // SAFETY: successful DPAPI call returns a LocalAlloc buffer of output.cbData bytes.
    let bytes =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    unsafe { windows_sys::Win32::Foundation::LocalFree(output.pbData as *mut core::ffi::c_void) };
    Ok(bytes)
}

/// Encrypt under the current Windows user and save atomically enough for lab use.
/// The plaintext token is validated before it ever touches disk.
pub fn save_token(path: &Path, token: &str) -> Result<(), G1StoreError> {
    G1Token::parse(token).map_err(|_| G1StoreError::InvalidToken)?;
    let cipher = protect(token.as_bytes())?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|_| G1StoreError::Io)?;
    }
    let tmp = path.with_extension("dpapi.tmp");
    fs::write(&tmp, &cipher).map_err(|_| G1StoreError::Io)?;
    replace_file(&tmp, path)?;
    Ok(())
}

pub fn load_token(path: &Path) -> Result<String, G1StoreError> {
    let cipher = fs::read(path).map_err(|_| G1StoreError::Io)?;
    let plain = unprotect(&cipher)?;
    let token = String::from_utf8(plain).map_err(|_| G1StoreError::InvalidToken)?;
    G1Token::parse(&token).map_err(|_| G1StoreError::InvalidToken)?;
    Ok(token)
}

/// Durable host-side sequence checkpoint. Stored together with the token under
/// DPAPI so a crash cannot roll back replay protection while retaining the token.
#[derive(Clone, PartialEq, Eq)]
pub struct G1Checkpoint {
    pub token: String,
    pub last_seq: u64,
}

impl std::fmt::Debug for G1Checkpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("G1Checkpoint")
            .field("token", &"[REDACTED]")
            .field("last_seq", &self.last_seq)
            .finish()
    }
}

pub fn save_checkpoint(path: &Path, checkpoint: &G1Checkpoint) -> Result<(), G1StoreError> {
    G1Token::parse(&checkpoint.token).map_err(|_| G1StoreError::InvalidToken)?;
    if checkpoint.last_seq > crate::g1_protocol::G1Client::MAX_SEQ {
        return Err(G1StoreError::InvalidToken);
    }
    let plain = format!(
        "g1checkpoint-v1\n{}\n{}",
        checkpoint.token, checkpoint.last_seq
    );
    let cipher = protect(plain.as_bytes())?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|_| G1StoreError::Io)?;
    }
    let tmp = path.with_extension("dpapi.tmp");
    fs::write(&tmp, &cipher).map_err(|_| G1StoreError::Io)?;
    replace_file(&tmp, path)?;
    Ok(())
}

pub fn load_checkpoint(path: &Path) -> Result<G1Checkpoint, G1StoreError> {
    let cipher = fs::read(path).map_err(|_| G1StoreError::Io)?;
    let plain = unprotect(&cipher)?;
    let text = String::from_utf8(plain).map_err(|_| G1StoreError::InvalidToken)?;
    let mut lines = text.lines();
    if lines.next() != Some("g1checkpoint-v1") {
        return Err(G1StoreError::InvalidToken);
    }
    let token = lines.next().ok_or(G1StoreError::InvalidToken)?.to_owned();
    let seq = lines
        .next()
        .ok_or(G1StoreError::InvalidToken)?
        .parse::<u64>()
        .map_err(|_| G1StoreError::InvalidToken)?;
    if lines.next().is_some() || seq > crate::g1_protocol::G1Client::MAX_SEQ {
        return Err(G1StoreError::InvalidToken);
    }
    G1Token::parse(&token).map_err(|_| G1StoreError::InvalidToken)?;
    Ok(G1Checkpoint {
        token,
        last_seq: seq,
    })
}

fn replace_file(tmp: &Path, path: &Path) -> Result<(), G1StoreError> {
    match fs::rename(tmp, path) {
        Ok(()) => Ok(()),
        Err(_) if path.is_file() => {
            fs::remove_file(path).map_err(|_| G1StoreError::Io)?;
            fs::rename(tmp, path).map_err(|_| G1StoreError::Io)
        }
        Err(_) => Err(G1StoreError::Io),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dpapi_roundtrip_and_tamper_rejection() {
        let dir = std::env::temp_dir().join(format!("air8783h-g1-dpapi-{}", std::process::id()));
        let path = dir.join("token.bin");
        let token = "cd".repeat(32);
        assert!(matches!(
            save_token(&path, "NOT-A-TOKEN"),
            Err(G1StoreError::InvalidToken)
        ));
        save_token(&path, &token).unwrap();
        let raw = fs::read(&path).unwrap();
        assert!(!raw.windows(token.len()).any(|w| w == token.as_bytes()));
        assert_eq!(load_token(&path).unwrap(), token);
        let mut bad = raw.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0xff;
        fs::write(&path, bad).unwrap();
        assert!(matches!(load_token(&path), Err(G1StoreError::Crypto)));
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn dpapi_checkpoint_preserves_monotonic_progress_and_redacts_debug() {
        let dir =
            std::env::temp_dir().join(format!("air8783h-g1-dpapi-seq-{}", std::process::id()));
        let path = dir.join("checkpoint.bin");
        let checkpoint = G1Checkpoint {
            token: "ef".repeat(32),
            last_seq: 123,
        };
        save_checkpoint(&path, &checkpoint).unwrap();
        assert!(!format!("{checkpoint:?}").contains(&checkpoint.token));
        assert_eq!(load_checkpoint(&path).unwrap(), checkpoint);
        let too_high = G1Checkpoint {
            token: "ef".repeat(32),
            last_seq: u64::MAX,
        };
        assert!(matches!(
            save_checkpoint(&path, &too_high),
            Err(G1StoreError::InvalidToken)
        ));
        let _ = fs::remove_dir_all(&dir);
    }
}
