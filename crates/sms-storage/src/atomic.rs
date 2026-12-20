//! Atomic same-directory file publication.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{StorageError, StorageResult};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temporary_path(target: &Path) -> StorageResult<PathBuf> {
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(StorageError::Io(format!(
            "target directory does not exist: {}",
            parent.display()
        )));
    }
    let name = target
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| StorageError::Io("export target has an invalid name".to_owned()))?;
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(".{name}.tmp-{}-{counter}", std::process::id())))
}

fn write_temp(target: &Path, bytes: &[u8]) -> StorageResult<PathBuf> {
    let mut last_error = None;
    for _ in 0..16 {
        let temp = temporary_path(target)?;
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(mut file) => {
                let result = (|| -> std::io::Result<()> {
                    file.write_all(bytes)?;
                    file.flush()?;
                    file.sync_all()?;
                    Ok(())
                })();
                if let Err(error) = result {
                    drop(file);
                    let _ = fs::remove_file(&temp);
                    return Err(StorageError::Io(error.to_string()));
                }
                return Ok(temp);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
            }
            Err(error) => return Err(StorageError::Io(error.to_string())),
        }
    }
    Err(StorageError::Io(format!(
        "could not allocate a temporary export file: {}",
        last_error.map_or_else(|| "unknown error".to_owned(), |error| error.to_string())
    )))
}

#[cfg(windows)]
fn replace_file(target: &Path, temp: &Path) -> StorageResult<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, ReplaceFileW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        REPLACEFILE_WRITE_THROUGH,
    };

    let wide = |path: &Path| -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let target_wide = wide(target);
    let temp_wide = wide(temp);

    // SAFETY: Path buffers are NUL-terminated UTF-16, live for the call,
    // and optional backup/exclude/reserved pointers are null as documented.
    // Try ReplaceFileW directly; checking exists() first is a TOCTOU race.
    let replaced = unsafe {
        ReplaceFileW(
            target_wide.as_ptr(),
            temp_wide.as_ptr(),
            std::ptr::null(),
            REPLACEFILE_WRITE_THROUGH,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if replaced != 0 {
        return Ok(());
    }
    let replace_error = std::io::Error::last_os_error();
    if replace_error.raw_os_error() != Some(ERROR_FILE_NOT_FOUND as i32) {
        return Err(StorageError::Io(format!(
            "atomic replace failed: {}",
            replace_error
        )));
    }

    // The target did not exist when ReplaceFileW ran. Publish the temp file as
    // the new target through a same-volume move.
    let ok = unsafe {
        MoveFileExW(
            temp_wide.as_ptr(),
            target_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(StorageError::Io(format!(
            "atomic move failed: {}",
            std::io::Error::last_os_error()
        )))
    }
}

#[cfg(not(windows))]
fn replace_file(target: &Path, temp: &Path) -> StorageResult<()> {
    fs::rename(temp, target).map_err(|error| StorageError::Io(error.to_string()))
}

/// Publish `bytes` to `target` via a flushed temp file in the same directory.
/// If publication fails, the previous target (if any) is left untouched and the
/// temp file is removed.
pub fn atomic_write(target: &Path, bytes: &[u8]) -> StorageResult<()> {
    let temp = write_temp(target, bytes)?;
    if let Err(error) = replace_file(target, &temp) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

/// Stage both compatibility files before replacing either target.
pub fn atomic_write_pair(
    first_target: &Path,
    first_bytes: &[u8],
    second_target: &Path,
    second_bytes: &[u8],
) -> StorageResult<()> {
    let first_temp = write_temp(first_target, first_bytes)?;
    let second_temp = match write_temp(second_target, second_bytes) {
        Ok(temp) => temp,
        Err(error) => {
            let _ = fs::remove_file(&first_temp);
            return Err(error);
        }
    };
    if let Err(error) = replace_file(first_target, &first_temp) {
        let _ = fs::remove_file(&first_temp);
        let _ = fs::remove_file(&second_temp);
        return Err(error);
    }
    if let Err(error) = replace_file(second_target, &second_temp) {
        let _ = fs::remove_file(&second_temp);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let base = std::env::temp_dir();
            let pid = std::process::id();
            for _ in 0..64 {
                let id = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
                let path = base.join(format!("sms-storage-atomic-{label}-{pid}-{id}"));
                match fs::create_dir(&path) {
                    Ok(()) => return Self { path },
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(err) => panic!("create temp dir {}: {err}", path.display()),
                }
            }
            panic!("could not allocate unique temp dir for {label}");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn entry_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("read test dir")
            .map(|e| {
                e.expect("read dir entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    fn assert_io_err(result: StorageResult<()>) {
        assert!(
            matches!(result, Err(StorageError::Io(_))),
            "expected StorageError::Io, got {result:?}"
        );
    }

    fn make_sentinel_dir(parent: &Path, name: &str, data: &[u8]) -> (PathBuf, PathBuf) {
        let dir = parent.join(name);
        fs::create_dir(&dir).expect("create target dir");
        let sentinel = dir.join("keep.txt");
        fs::write(&sentinel, data).expect("seed sentinel");
        (dir, sentinel)
    }

    #[test]
    fn atomic_write_creates_and_overwrites_exact_bytes() {
        let dir = TempDir::new("write");
        let target = dir.path.join("target.bin");
        let initial = b"initial-payload-0123456789".repeat(256);
        let binary_with_nul = b"\x00\x01\x02\x00hello\r\n\xff\xfe\x00";
        let large_binary: Vec<u8> = (0..8192usize).map(|i| ((i * 31) & 0xff) as u8).collect();

        for payload in [
            &initial[..],
            &b""[..],
            &binary_with_nul[..],
            &large_binary[..],
        ] {
            atomic_write(&target, payload).expect("atomic_write should succeed");
            assert_eq!(fs::read(&target).expect("read target"), payload);
            assert_eq!(entry_names(&dir.path), vec!["target.bin"]);
        }
    }

    #[test]
    fn atomic_write_rejects_missing_parent_and_invalid_target() {
        let dir = TempDir::new("invalid");
        let missing_parent = dir.path.join("missing");
        assert_io_err(atomic_write(&missing_parent.join("out.bin"), b"data"));
        assert!(!missing_parent.exists());

        assert_io_err(atomic_write(&dir.path.join(".."), b"data"));
        assert!(entry_names(&dir.path).is_empty());

        let file_parent = dir.path.join("file_parent");
        fs::write(&file_parent, b"keep").expect("seed file_parent");
        assert_io_err(atomic_write(&file_parent.join("child.bin"), b"data"));
        assert_eq!(fs::read(&file_parent).expect("read file_parent"), b"keep");
        assert_eq!(entry_names(&dir.path), vec!["file_parent"]);
    }

    #[test]
    fn atomic_write_pair_writes_both_exact_contents() {
        let dir = TempDir::new("pair-ok");
        let first = dir.path.join("first.bin");
        let second = dir.path.join("second.bin");
        let first_next = b"pair-first-\x00-".repeat(400);
        let second_next = b"\x00second\r\n\xff\x00payload";

        atomic_write_pair(&first, b"init\x00one", &second, b"").expect("pair create");
        assert_eq!(fs::read(&first).expect("read first"), b"init\x00one");
        assert_eq!(fs::read(&second).expect("read second"), b"");
        assert_eq!(entry_names(&dir.path), vec!["first.bin", "second.bin"]);

        atomic_write_pair(&first, &first_next, &second, second_next).expect("pair overwrite");
        assert_eq!(fs::read(&first).expect("read first"), first_next);
        assert_eq!(fs::read(&second).expect("read second"), second_next);
        assert_eq!(entry_names(&dir.path), vec!["first.bin", "second.bin"]);
    }

    #[test]
    fn atomic_write_pair_second_staging_failure_preserves_first_and_cleans_temp() {
        let dir = TempDir::new("pair-stage-fail");
        let first_dir = dir.path.join("first");
        let second_dir = dir.path.join("second");
        fs::create_dir(&first_dir).expect("create first dir");
        fs::create_dir(&second_dir).expect("create second dir");
        let first = first_dir.join("first.bin");
        let original = b"preserve-me-\x00-original";
        fs::write(&first, original).expect("seed first");
        let missing_parent = second_dir.join("missing");
        let second = missing_parent.join("second.bin");

        assert_io_err(atomic_write_pair(
            &first,
            b"new-first",
            &second,
            b"new-second",
        ));
        assert_eq!(fs::read(&first).expect("read first"), original);
        assert!(!missing_parent.exists());
        assert_eq!(entry_names(&first_dir), vec!["first.bin"]);
        assert!(entry_names(&second_dir).is_empty());

        let absent = first_dir.join("absent.bin");
        assert_io_err(atomic_write_pair(&absent, b"new-a", &second, b"new-b"));
        assert!(!absent.exists());
        assert_eq!(entry_names(&first_dir), vec!["first.bin"]);
    }

    #[test]
    fn atomic_write_publication_failure_preserves_target_and_removes_temp() {
        let dir = TempDir::new("pub-fail");
        let (target_dir, sentinel) = make_sentinel_dir(&dir.path, "existing_dir", b"untouched");

        assert_io_err(atomic_write(&target_dir, b"replacement"));
        assert!(target_dir.is_dir());
        assert_eq!(fs::read(&sentinel).expect("read sentinel"), b"untouched");
        assert_eq!(entry_names(&dir.path), vec!["existing_dir"]);
        assert_eq!(entry_names(&target_dir), vec!["keep.txt"]);
    }

    #[test]
    fn atomic_write_pair_first_publication_failure_preserves_second_and_cleans_temps() {
        let dir = TempDir::new("pair-first-pub-fail");
        let (first_dir, sentinel) = make_sentinel_dir(&dir.path, "first_dir", b"dir-sentinel");
        let second = dir.path.join("second.bin");
        fs::write(&second, b"old-second").expect("seed second");

        assert_io_err(atomic_write_pair(
            &first_dir,
            b"new-first",
            &second,
            b"new-second",
        ));
        assert!(first_dir.is_dir());
        assert_eq!(fs::read(&sentinel).expect("read sentinel"), b"dir-sentinel");
        assert_eq!(fs::read(&second).expect("read second"), b"old-second");
        assert_eq!(entry_names(&dir.path), vec!["first_dir", "second.bin"]);
        assert_eq!(entry_names(&first_dir), vec!["keep.txt"]);
    }

    #[test]
    fn atomic_write_pair_second_publication_failure_returns_error_and_removes_temps() {
        let dir = TempDir::new("pair-second-pub-fail");
        let first = dir.path.join("first.bin");
        fs::write(&first, b"old-first").expect("seed first");
        let (second_dir, sentinel) = make_sentinel_dir(&dir.path, "second_dir", b"untouched");

        assert_io_err(atomic_write_pair(
            &first,
            b"new-first",
            &second_dir,
            b"new-second",
        ));
        // No rollback is promised for first_target; forbid corruption/truncation only.
        let first_after = fs::read(&first).expect("read first");
        assert!(first_after == b"old-first" || first_after == b"new-first");
        assert!(second_dir.is_dir());
        assert_eq!(fs::read(&sentinel).expect("read sentinel"), b"untouched");
        assert_eq!(entry_names(&dir.path), vec!["first.bin", "second_dir"]);
        assert_eq!(entry_names(&second_dir), vec!["keep.txt"]);
    }
}
