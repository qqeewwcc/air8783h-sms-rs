//! Compatibility CSV/TXT rendering and atomic publication.

use std::fs;
use std::path::Path;

use redb::{ReadableDatabase, ReadableTable};
use sms_core::format_local_timestamp;

use crate::atomic::{atomic_write, atomic_write_pair};
use crate::codec::{decode_json, MessageRecord, MESSAGES};
use crate::error::{StorageError, StorageResult};
use crate::store::RedbStore;

const CSV_HEADER: &str = "时间,来信号码,内容\r\n";
const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

impl RedbStore {
    fn export_records(&self) -> StorageResult<Vec<MessageRecord>> {
        let txn = self.db.begin_read()?;
        let messages = txn.open_table(MESSAGES)?;
        let mut records = Vec::new();
        for entry in messages.iter()? {
            let (_, raw) = entry?;
            records.push(decode_json::<MessageRecord>(raw.value(), "message")?);
        }
        Ok(records)
    }

    fn local_time_or_error(&self, occurred_at_ms: i64) -> StorageResult<String> {
        format_local_timestamp(occurred_at_ms, self.timezone.as_ref())
            .ok_or_else(|| StorageError::Export("local timestamp conversion failed".to_owned()))
    }

    /// Render `sms.csv`: UTF-8 without BOM, CRLF, three-column header, four
    /// columns per record, quoted peer/body/direction. Body CR/LF each become a
    /// single space; embedded quotes are doubled.
    pub fn render_compatibility_csv(&self) -> StorageResult<Vec<u8>> {
        let records = self.export_records()?;
        let mut output = Vec::new();
        output.extend_from_slice(CSV_HEADER.as_bytes());
        for record in records {
            let time = self.local_time_or_error(record.occurred_at_ms)?;
            let peer = record.peer.replace(['\r', '\n'], " ");
            let body = record.body.replace(['\r', '\n'], " ");
            let peer_escaped = peer.replace('"', "\"\"");
            let body_escaped = body.replace('"', "\"\"");
            output.extend_from_slice(
                format!(
                    "{time},\"{peer_escaped}\",\"{body_escaped}\",\"{}\"\r\n",
                    record.direction.as_str()
                )
                .as_bytes(),
            );
        }
        Ok(output)
    }

    /// Render `sms.txt`: UTF-8 BOM + CRLF, records
    /// `[time] peer\r\nbody\r\n\r\n`; body newlines are preserved verbatim.
    pub fn render_compatibility_txt(&self) -> StorageResult<Vec<u8>> {
        let records = self.export_records()?;
        let mut output = Vec::new();
        output.extend_from_slice(UTF8_BOM);
        for record in records {
            let time = self.local_time_or_error(record.occurred_at_ms)?;
            output.extend_from_slice(b"[");
            output.extend_from_slice(time.as_bytes());
            output.extend_from_slice(b"] ");
            output.extend_from_slice(record.peer.as_bytes());
            output.extend_from_slice(b"\r\n");
            output.extend_from_slice(record.body.as_bytes());
            output.extend_from_slice(b"\r\n\r\n");
        }
        Ok(output)
    }

    /// Atomically write one compatibility CSV file.
    pub fn export_compatibility_csv(&self, path: &Path) -> StorageResult<()> {
        let bytes = self.render_compatibility_csv()?;
        atomic_write(path, &bytes)
    }

    /// Atomically write one compatibility TXT file.
    pub fn export_compatibility_txt(&self, path: &Path) -> StorageResult<()> {
        let bytes = self.render_compatibility_txt()?;
        atomic_write(path, &bytes)
    }

    /// Render both files fully, then publish each with same-directory atomic
    /// replacement. Any failure before publication leaves existing targets
    /// untouched.
    pub fn export_compatibility(&self, csv_path: &Path, txt_path: &Path) -> StorageResult<()> {
        let csv_bytes = self.render_compatibility_csv()?;
        let txt_bytes = self.render_compatibility_txt()?;
        atomic_write_pair(csv_path, &csv_bytes, txt_path, &txt_bytes)
    }

    /// Convenience: export `sms.csv` and `sms.txt` into an existing or new
    /// caller-selected directory. This never writes to the legacy directory
    /// unless the caller explicitly passes it.
    pub fn export_compatibility_to_dir(&self, directory: &Path) -> StorageResult<()> {
        fs::create_dir_all(directory)?;
        self.export_compatibility(&directory.join("sms.csv"), &directory.join("sms.txt"))
    }
}
