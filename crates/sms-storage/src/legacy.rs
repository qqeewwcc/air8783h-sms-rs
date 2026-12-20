//! Read-only legacy data import, RFC 4180 CSV parsing and migration reporting.
//!
//! Source files are opened read-only and held in bounded memory for this
//! attempt; no copy of private SMS is staged on disk. Source size/mtime/SHA-256
//! are checked before commit. Nothing under the legacy source directory is
//! ever created or modified.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use redb::{ReadableDatabase, ReadableTable, ReadableTableMetadata};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sms_core::{
    format_naive_timestamp, parse_local_timestamp, CloseAction, DimLevel, Direction, LocalTimezone,
    MessageStatus, Preferences, WindowBounds,
};

use crate::atomic::atomic_write;
use crate::codec::{
    encode_json, part_key, peer_key, MessageRecord, PrefRow, SeenRecord, JOBS, LEGACY_ROWS,
    LEGACY_RUNS, MESSAGES, META, META_LEGACY_IMPORT_V1, META_NEXT_LEGACY_RUN_ID,
    META_NEXT_MESSAGE_SEQ, PARTS, PEER_INDEX, PREFERENCES, PUBLIC_IDS, SCHEMA_VERSION, SEEN,
};
use crate::error::{StorageError, StorageResult};

/// Hard cap for any legacy file read into memory during migration.
const MAX_LEGACY_FILE_BYTES: u64 = 64 * 1024 * 1024;
use crate::store::{window_bounds_valid, write_pref_row, RedbStore};

/// Digest metadata for one legacy source file. No file content is included.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyFileDigest {
    pub bytes: u64,
    pub sha256: String,
    pub modified_unix_ms: Option<i64>,
}

/// Digests of all legacy files considered (optional files may be absent).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacySourceDigests {
    pub sms_csv: Option<LegacyFileDigest>,
    pub sms_txt: Option<LegacyFileDigest>,
    pub seen_ids: Option<LegacyFileDigest>,
    pub settings: Option<LegacyFileDigest>,
}

/// One rejected CSV data record. Contains only record/line numbers and a fixed
/// error code, never the row text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyRejectedRow {
    pub record_no: u64,
    pub line_no: u64,
    pub code: String,
}

/// Migration report written as `migration-report.json` (default) and stored in
/// `legacy_import_runs`. It contains counts, hashes and fixed codes only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyImportReport {
    pub run_id: u64,
    pub schema_version: u32,
    pub imported_at_ms: i64,
    pub imported_messages: u64,
    pub imported_inbound: u64,
    pub imported_outbound: u64,
    pub imported_seen_ids: u64,
    pub degraded_rows: u64,
    pub rejected: Vec<LegacyRejectedRow>,
    pub sources: LegacySourceDigests,
    pub wallpaper_reset: bool,
    pub settings_migrated: bool,
    pub txt_present: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum LegacyImportOutcome {
    Imported(LegacyImportReport),
    SkippedAlreadyImported { run_id: u64 },
}

/// Caller-selected source and report locations for one import attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyImportOptions {
    pub source_dir: PathBuf,
    /// Defaults to `<new_data_dir>/migration-report.json`.
    pub report_path: Option<PathBuf>,
    /// Only honoured when the new database is completely empty.
    pub force_reimport: bool,
}

impl LegacyImportOptions {
    #[must_use]
    pub fn new(source_dir: impl Into<PathBuf>) -> Self {
        Self {
            source_dir: source_dir.into(),
            report_path: None,
            force_reimport: false,
        }
    }
}

/// One valid legacy CSV data record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyCsvRow {
    /// 1-based data record ordinal excluding the header (stored as legacy_row_no).
    pub ordinal: u64,
    pub line_no: u64,
    pub time_text: String,
    pub peer: String,
    pub body: String,
    pub direction: Direction,
    pub occurred_at_ms: i64,
    /// True when the legacy timestamp could not be parsed and import time was
    /// substituted (reported explicitly, never silent).
    pub degraded: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyCsvParse {
    pub rows: Vec<LegacyCsvRow>,
    pub rejected: Vec<LegacyRejectedRow>,
    pub degraded_rows: u64,
}

#[derive(Clone, Debug)]
struct FileSnapshot {
    bytes: Vec<u8>,
    digest: LegacyFileDigest,
}

fn modified_unix_ms(metadata: &fs::Metadata) -> Option<i64> {
    metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn read_snapshot(path: &Path, name: &str) -> StorageResult<Option<FileSnapshot>> {
    let before = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(StorageError::Io(error.to_string())),
    };
    if before.file_type().is_symlink() || !before.is_file() {
        return Err(StorageError::LegacyInvalid(format!(
            "{name} is not a regular file (links are rejected)"
        )));
    }
    if before.len() > MAX_LEGACY_FILE_BYTES {
        return Err(StorageError::LegacyInvalid(format!(
            "{name} exceeds the safe migration size limit"
        )));
    }
    let mut file = File::open(path)?;
    let mut bytes = Vec::with_capacity(usize::try_from(before.len()).unwrap_or(0));
    file.read_to_end(&mut bytes)?;
    let after = fs::metadata(path)?;
    if before.len() != after.len() || modified_unix_ms(&before) != modified_unix_ms(&after) {
        return Err(StorageError::LegacySourceChanged(name.to_owned()));
    }
    let digest = LegacyFileDigest {
        bytes: bytes.len() as u64,
        sha256: sha256_hex(&bytes),
        modified_unix_ms: modified_unix_ms(&after),
    };
    Ok(Some(FileSnapshot { bytes, digest }))
}

fn verify_snapshot(path: &Path, name: &str, expected: Option<&FileSnapshot>) -> StorageResult<()> {
    match expected {
        None => match fs::symlink_metadata(path) {
            Ok(_) => Err(StorageError::LegacySourceChanged(name.to_owned())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(StorageError::Io(error.to_string())),
        },
        Some(snapshot) => {
            let metadata = fs::symlink_metadata(path)
                .map_err(|_| StorageError::LegacySourceChanged(name.to_owned()))?;
            if metadata.file_type().is_symlink()
                || metadata.len() != snapshot.digest.bytes
                || modified_unix_ms(&metadata) != snapshot.digest.modified_unix_ms
            {
                return Err(StorageError::LegacySourceChanged(name.to_owned()));
            }
            let mut bytes = Vec::new();
            File::open(path)
                .map_err(|_| StorageError::LegacySourceChanged(name.to_owned()))?
                .take(MAX_LEGACY_FILE_BYTES + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() as u64 != snapshot.digest.bytes
                || sha256_hex(&bytes) != snapshot.digest.sha256
            {
                return Err(StorageError::LegacySourceChanged(name.to_owned()));
            }
            Ok(())
        }
    }
}

fn verify_sources(
    source_dir: &Path,
    csv: &FileSnapshot,
    txt: &Option<FileSnapshot>,
    seen: &Option<FileSnapshot>,
    settings: &Option<FileSnapshot>,
) -> StorageResult<()> {
    verify_snapshot(&source_dir.join("sms.csv"), "sms.csv", Some(csv))?;
    verify_snapshot(&source_dir.join("sms.txt"), "sms.txt", txt.as_ref())?;
    verify_snapshot(
        &source_dir.join("app").join("seen_ids.txt"),
        "app/seen_ids.txt",
        seen.as_ref(),
    )?;
    verify_snapshot(
        &source_dir.join("settings.json"),
        "settings.json",
        settings.as_ref(),
    )?;
    Ok(())
}

fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

#[derive(Debug)]
struct CsvRecord {
    fields: Vec<String>,
    line_no: u64,
}

#[derive(Debug)]
enum CsvItem {
    Record(CsvRecord),
    Error { line_no: u64, code: &'static str },
}

/// Small RFC 4180 parser: quoted fields, doubled quotes, commas and embedded
/// CR/LF inside quotes; malformed records are isolated and parsing resumes at
/// the next physical line.
fn parse_csv_records(text: &str) -> Vec<CsvItem> {
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0usize;
    let mut line = 1u64;
    let mut output = Vec::new();

    while index < chars.len() {
        let start_index = index;
        let start_line = line;
        let mut fields: Vec<String> = Vec::new();
        let mut field = String::new();
        let mut in_quotes = false;
        let mut after_quote = false;
        let mut started = false;
        let mut error: Option<&'static str> = None;

        loop {
            if index >= chars.len() {
                if in_quotes {
                    error = Some("UNCLOSED_QUOTE");
                } else if started || !fields.is_empty() || !field.is_empty() || after_quote {
                    fields.push(std::mem::take(&mut field));
                }
                break;
            }
            let ch = chars[index];
            if in_quotes {
                match ch {
                    '"' => {
                        if index + 1 < chars.len() && chars[index + 1] == '"' {
                            field.push('"');
                            index += 2;
                        } else {
                            in_quotes = false;
                            after_quote = true;
                            index += 1;
                        }
                    }
                    '\r' => {
                        if index + 1 < chars.len() && chars[index + 1] == '\n' {
                            field.push('\r');
                            field.push('\n');
                            index += 2;
                        } else {
                            field.push('\r');
                            index += 1;
                        }
                        line += 1;
                        started = true;
                    }
                    '\n' => {
                        field.push('\n');
                        index += 1;
                        line += 1;
                        started = true;
                    }
                    other => {
                        field.push(other);
                        index += 1;
                        started = true;
                    }
                }
                continue;
            }
            if after_quote {
                match ch {
                    ',' => {
                        fields.push(std::mem::take(&mut field));
                        after_quote = false;
                        started = true;
                        index += 1;
                    }
                    '\r' => {
                        index += 1;
                        if index < chars.len() && chars[index] == '\n' {
                            index += 1;
                        }
                        fields.push(std::mem::take(&mut field));
                        line += 1;
                        break;
                    }
                    '\n' => {
                        index += 1;
                        fields.push(std::mem::take(&mut field));
                        line += 1;
                        break;
                    }
                    ' ' | '\t' => {
                        index += 1;
                    }
                    _ => {
                        error = Some("INVALID_AFTER_QUOTE");
                        while index < chars.len() && chars[index] != '\r' && chars[index] != '\n' {
                            index += 1;
                        }
                        consume_line_break(&chars, &mut index, &mut line);
                        break;
                    }
                }
                continue;
            }
            match ch {
                '"' if field.is_empty() => {
                    in_quotes = true;
                    started = true;
                    index += 1;
                }
                '"' => {
                    error = Some("INVALID_QUOTE");
                    while index < chars.len() && chars[index] != '\r' && chars[index] != '\n' {
                        index += 1;
                    }
                    consume_line_break(&chars, &mut index, &mut line);
                    break;
                }
                ',' => {
                    fields.push(std::mem::take(&mut field));
                    started = true;
                    index += 1;
                }
                '\r' | '\n' => {
                    consume_line_break(&chars, &mut index, &mut line);
                    fields.push(std::mem::take(&mut field));
                    started = true;
                    break;
                }
                other => {
                    field.push(other);
                    started = true;
                    index += 1;
                }
            }
        }

        if let Some(code) = error {
            output.push(CsvItem::Error {
                line_no: start_line,
                code,
            });
            if code == "UNCLOSED_QUOTE" {
                match find_next_line_start(&chars, start_index, start_line) {
                    Some((next_index, next_line)) => {
                        index = next_index;
                        line = next_line;
                    }
                    None => break,
                }
            }
        } else if started || !fields.is_empty() {
            output.push(CsvItem::Record(CsvRecord {
                fields,
                line_no: start_line,
            }));
        }
    }
    output
}

fn consume_line_break(chars: &[char], index: &mut usize, line: &mut u64) {
    if *index < chars.len() {
        if chars[*index] == '\r' {
            *index += 1;
            if *index < chars.len() && chars[*index] == '\n' {
                *index += 1;
            }
            *line += 1;
        } else if chars[*index] == '\n' {
            *index += 1;
            *line += 1;
        }
    }
}

fn find_next_line_start(
    chars: &[char],
    start_index: usize,
    start_line: u64,
) -> Option<(usize, u64)> {
    let mut index = start_index;
    while index < chars.len() && chars[index] != '\r' && chars[index] != '\n' {
        index += 1;
    }
    if index >= chars.len() {
        return None;
    }
    let mut line = start_line;
    consume_line_break(chars, &mut index, &mut line);
    Some((index, line))
}

/// Parse legacy `sms.csv` bytes. Accepts optional UTF-8 BOM, CRLF/LF records,
/// three-column rows (direction defaults to `in`) and four-column rows with
/// explicit `in`/`out`. Invalid rows are reported and do not abort valid rows.
pub fn parse_legacy_csv_bytes(
    bytes: &[u8],
    timezone: &dyn LocalTimezone,
    import_now_ms: i64,
) -> StorageResult<LegacyCsvParse> {
    let text = std::str::from_utf8(strip_bom(bytes))
        .map_err(|_| StorageError::LegacyInvalid("sms.csv is not valid UTF-8".to_owned()))?;
    let mut items = parse_csv_records(text).into_iter();
    let Some(first) = items.next() else {
        return Err(StorageError::LegacyInvalid("sms.csv is empty".to_owned()));
    };
    match first {
        CsvItem::Record(record) if record.fields == ["时间", "来信号码", "内容"] => {}
        _ => {
            return Err(StorageError::LegacyInvalid(
                "sms.csv header is invalid".to_owned(),
            ));
        }
    }

    let mut rows = Vec::new();
    let mut rejected = Vec::new();
    let mut degraded_rows = 0u64;
    for (index, item) in items.enumerate() {
        let ordinal = index as u64 + 1;
        match item {
            CsvItem::Error { line_no, code } => rejected.push(LegacyRejectedRow {
                record_no: ordinal,
                line_no,
                code: code.to_owned(),
            }),
            CsvItem::Record(record) => {
                if record.fields.len() != 3 && record.fields.len() != 4 {
                    rejected.push(LegacyRejectedRow {
                        record_no: ordinal,
                        line_no: record.line_no,
                        code: "INVALID_FIELD_COUNT".to_owned(),
                    });
                    continue;
                }
                let direction = match record.fields.get(3).map(String::as_str) {
                    None | Some("in") => Direction::In,
                    Some("out") => Direction::Out,
                    Some(_) => {
                        rejected.push(LegacyRejectedRow {
                            record_no: ordinal,
                            line_no: record.line_no,
                            code: "INVALID_DIRECTION".to_owned(),
                        });
                        continue;
                    }
                };
                let time_text = record.fields[0].clone();
                let parsed = parse_local_timestamp(&time_text, timezone);
                let degraded = parsed.is_none();
                if degraded {
                    degraded_rows += 1;
                }
                rows.push(LegacyCsvRow {
                    ordinal,
                    line_no: record.line_no,
                    time_text,
                    peer: record.fields[1].clone(),
                    body: record.fields[2].clone(),
                    direction,
                    occurred_at_ms: parsed.unwrap_or(import_now_ms),
                    degraded,
                });
            }
        }
    }
    Ok(LegacyCsvParse {
        rows,
        rejected,
        degraded_rows,
    })
}

/// Parse opaque legacy seen ids: optional BOM, CR/LF stripped, empty lines
/// skipped, duplicates removed without interpreting the id shape.
pub fn parse_legacy_seen_ids(bytes: &[u8]) -> StorageResult<Vec<String>> {
    let text = std::str::from_utf8(strip_bom(bytes))
        .map_err(|_| StorageError::LegacyInvalid("seen_ids.txt is not valid UTF-8".to_owned()))?;
    let mut seen = HashSet::new();
    let mut ordered = Vec::new();
    for raw_line in text.split('\n') {
        let line = raw_line
            .trim_end_matches('\r')
            .strip_prefix('\u{feff}')
            .unwrap_or_else(|| raw_line.trim_end_matches('\r'));
        if !line.is_empty() && seen.insert(line.to_owned()) {
            ordered.push(line.to_owned());
        }
    }
    Ok(ordered)
}

fn parse_legacy_settings(bytes: Option<&[u8]>) -> (Preferences, bool, bool) {
    let Some(bytes) = bytes else {
        return (Preferences::default(), false, false);
    };
    let Ok(text) = std::str::from_utf8(strip_bom(bytes)) else {
        return (Preferences::default(), false, false);
    };
    let Ok(serde_json::Value::Object(object)) = serde_json::from_str::<serde_json::Value>(text)
    else {
        return (Preferences::default(), false, false);
    };

    let mut preferences = Preferences::default();
    let mut wallpaper_reset = false;
    let mut recognized = false;
    if let Some(serde_json::Value::String(background)) = object.get("background") {
        recognized = true;
        if !background.is_empty() {
            wallpaper_reset = true;
        }
    }
    preferences.background = String::new();

    if let Some(dim) = object.get("dim").and_then(serde_json::Value::as_str) {
        preferences.dim = match dim {
            "none" => DimLevel::None,
            "weak" => DimLevel::Weak,
            "strong" => DimLevel::Strong,
            _ => DimLevel::None,
        };
        recognized = true;
    }
    if let Some(action) = object
        .get("closeAction")
        .and_then(serde_json::Value::as_str)
    {
        preferences.close_action = match action {
            "" => CloseAction::Ask,
            "minimize" => CloseAction::Minimize,
            "exit" => CloseAction::Exit,
            _ => CloseAction::Ask,
        };
        recognized = true;
    }
    if let Some(serde_json::Value::Object(window)) = object.get("window") {
        let w = window.get("w").and_then(serde_json::Value::as_i64);
        let h = window.get("h").and_then(serde_json::Value::as_i64);
        let l = window.get("l").and_then(serde_json::Value::as_i64);
        let t = window.get("t").and_then(serde_json::Value::as_i64);
        if let (Some(w), Some(h), Some(l), Some(t)) = (w, h, l, t) {
            if let (Ok(w), Ok(h), Ok(l), Ok(t)) = (
                u32::try_from(w),
                u32::try_from(h),
                i32::try_from(l),
                i32::try_from(t),
            ) {
                let bounds = WindowBounds { w, h, l, t };
                if window_bounds_valid(&bounds) {
                    preferences.window = Some(bounds);
                    recognized = true;
                }
            }
        }
    }
    (preferences, wallpaper_reset, recognized)
}

impl RedbStore {
    fn legacy_marker(&self) -> StorageResult<Option<u64>> {
        let txn = self.db.begin_read()?;
        let meta = txn.open_table(META)?;
        let Some(guard) = meta.get(META_LEGACY_IMPORT_V1)? else {
            return Ok(None);
        };
        let run_id = guard
            .value()
            .parse::<u64>()
            .map_err(|_| StorageError::Corrupted("legacy marker is invalid".to_owned()))?;
        Ok(Some(run_id))
    }

    fn next_legacy_run_id(&self) -> StorageResult<u64> {
        let txn = self.db.begin_read()?;
        let meta = txn.open_table(META)?;
        let next = match meta.get(META_NEXT_LEGACY_RUN_ID)? {
            Some(guard) => guard
                .value()
                .parse::<u64>()
                .map_err(|_| StorageError::Corrupted("next_legacy_run_id is invalid".to_owned()))?,
            None => 1,
        };
        Ok(next.max(1))
    }

    fn is_empty_for_reimport(&self) -> StorageResult<bool> {
        let txn = self.db.begin_read()?;
        Ok(txn.open_table(MESSAGES)?.len()? == 0
            && txn.open_table(SEEN)?.len()? == 0
            && txn.open_table(JOBS)?.len()? == 0
            && txn.open_table(LEGACY_RUNS)?.len()? == 0
            && txn.open_table(PREFERENCES)?.len()? == 0
            && txn.open_table(PUBLIC_IDS)?.len()? == 0
            && txn.open_table(LEGACY_ROWS)?.len()? == 0
            && txn.open_table(PARTS)?.len()? == 0)
    }

    /// Import legacy files from `options.source_dir` into this new store.
    /// Default re-run returns `SkippedAlreadyImported`; forced re-import only
    /// succeeds on a completely empty database.
    pub fn import_legacy(
        &self,
        options: &LegacyImportOptions,
    ) -> StorageResult<LegacyImportOutcome> {
        let _guard = self.lock_writes();
        if let Some(existing_run_id) = self.legacy_marker()? {
            if !options.force_reimport {
                return Ok(LegacyImportOutcome::SkippedAlreadyImported {
                    run_id: existing_run_id,
                });
            }
            if !self.is_empty_for_reimport()? {
                return Err(StorageError::LegacyNotEmpty);
            }
        }
        if !self.is_empty_for_reimport()? {
            return Err(StorageError::LegacyNotEmpty);
        }

        let source_dir = &options.source_dir;
        let report_path = options
            .report_path
            .clone()
            .unwrap_or_else(|| self.data_dir.join("migration-report.json"));
        if let (Ok(canonical_source), Some(parent)) =
            (fs::canonicalize(source_dir), report_path.parent())
        {
            if let Ok(canonical_parent) = fs::canonicalize(parent) {
                if canonical_parent.starts_with(&canonical_source) {
                    return Err(StorageError::LegacyInvalid(
                        "report_path must not be inside the legacy source directory".to_owned(),
                    ));
                }
            }
        }
        let csv = read_snapshot(&source_dir.join("sms.csv"), "sms.csv")?
            .ok_or_else(|| StorageError::LegacyInvalid("sms.csv is missing".to_owned()))?;
        let txt = read_snapshot(&source_dir.join("sms.txt"), "sms.txt")?;
        let seen = read_snapshot(
            &source_dir.join("app").join("seen_ids.txt"),
            "app/seen_ids.txt",
        )?;
        let settings = read_snapshot(&source_dir.join("settings.json"), "settings.json")?;
        let run_id = self.next_legacy_run_id()?;
        let import_now_ms = self.clock.now_unix_ms();

        let result = (|| -> StorageResult<LegacyImportOutcome> {
            let parsed = parse_legacy_csv_bytes(&csv.bytes, self.timezone.as_ref(), import_now_ms)?;
            let seen_ids = match &seen {
                Some(snapshot) => parse_legacy_seen_ids(&snapshot.bytes)?,
                None => Vec::new(),
            };
            let (preferences, wallpaper_reset, settings_migrated) =
                parse_legacy_settings(settings.as_ref().map(|snapshot| snapshot.bytes.as_slice()));
            let imported_inbound = parsed
                .rows
                .iter()
                .filter(|row| row.direction == Direction::In)
                .count() as u64;
            let imported_outbound = parsed.rows.len() as u64 - imported_inbound;
            let mut report = LegacyImportReport {
                run_id,
                schema_version: SCHEMA_VERSION,
                imported_at_ms: import_now_ms,
                imported_messages: parsed.rows.len() as u64,
                imported_inbound,
                imported_outbound,
                imported_seen_ids: 0,
                degraded_rows: parsed.degraded_rows,
                rejected: parsed.rejected.clone(),
                sources: LegacySourceDigests {
                    sms_csv: Some(csv.digest.clone()),
                    sms_txt: txt.as_ref().map(|snapshot| snapshot.digest.clone()),
                    seen_ids: seen.as_ref().map(|snapshot| snapshot.digest.clone()),
                    settings: settings.as_ref().map(|snapshot| snapshot.digest.clone()),
                },
                wallpaper_reset,
                settings_migrated,
                txt_present: txt.is_some(),
            };
            verify_sources(source_dir, &csv, &txt, &seen, &settings)?;

            let txn = self.db.begin_write()?;
            {
                let mut meta = txn.open_table(META)?;
                if meta.get(META_LEGACY_IMPORT_V1)?.is_some() && !options.force_reimport {
                    return Ok(LegacyImportOutcome::SkippedAlreadyImported { run_id });
                }
                let next_seq = match meta.get(META_NEXT_MESSAGE_SEQ)? {
                    Some(guard) => guard.value().parse::<u64>().map_err(|_| {
                        StorageError::Corrupted("next_message_seq is invalid".to_owned())
                    })?,
                    None => 1,
                }
                .max(1);
                let mut next_seq = next_seq;
                let mut seen_table = txn.open_table(SEEN)?;
                let mut inserted_seen = 0u64;
                for seen_id in &seen_ids {
                    if seen_table.get(seen_id.as_str())?.is_some() {
                        continue;
                    }
                    let seen_record = SeenRecord {
                        first_seen_at_ms: import_now_ms,
                        origin: SeenRecord::ORIGIN_LEGACY_SEEN_FILE.to_owned(),
                    };
                    let encoded_seen = encode_json(&seen_record)?;
                    seen_table.insert(seen_id.as_str(), encoded_seen.as_str())?;
                    inserted_seen += 1;
                }
                report.imported_seen_ids = inserted_seen;
                let encoded_report = serde_json::to_string(&report).map_err(|error| {
                    StorageError::Backend(format!("report encoding failed: {error}"))
                })?;

                let mut messages = txn.open_table(MESSAGES)?;
                let mut public_ids = txn.open_table(PUBLIC_IDS)?;
                let mut peer_index = txn.open_table(PEER_INDEX)?;
                let mut legacy_rows = txn.open_table(LEGACY_ROWS)?;
                for row in &parsed.rows {
                    let seq = next_seq;
                    next_seq = next_seq.checked_add(1).ok_or_else(|| {
                        StorageError::Corrupted("message sequence exhausted".to_owned())
                    })?;
                    let public_id = format!(
                        "legacy:{}:{}",
                        csv.digest.sha256.chars().take(16).collect::<String>(),
                        row.ordinal
                    );
                    let status = if row.direction == Direction::In {
                        MessageStatus::Received
                    } else {
                        // Old outbound rows were only locally acknowledged; do
                        // not upgrade them to delivered/submitted on migration.
                        MessageStatus::Unknown
                    };
                    let mut details = Vec::new();
                    if row.degraded {
                        details.push("legacy_time_unparsed");
                    }
                    if row.direction == Direction::Out {
                        details.push("legacy_import_outbound_unverified");
                    }
                    let status_detail = (!details.is_empty()).then(|| details.join("+"));
                    let record = MessageRecord {
                        public_id: public_id.clone(),
                        peer: row.peer.clone(),
                        direction: row.direction,
                        body: row.body.clone(),
                        occurred_at_ms: row.occurred_at_ms,
                        time_source: "legacy_local".to_owned(),
                        raw_time_text: Some(row.time_text.clone()),
                        received_at_ms: import_now_ms,
                        device_msg_id: None,
                        device_cached: false,
                        device_meta_time: None,
                        legacy_row_no: Some(row.ordinal),
                        job_request_id: None,
                        status,
                        status_detail,
                        read_at_ms: Some(import_now_ms),
                    };
                    let encoded = encode_json(&record)?;
                    messages.insert(seq, encoded.as_str())?;
                    public_ids.insert(public_id.as_str(), seq)?;
                    let index_key = peer_key(&row.peer, seq)?;
                    peer_index.insert(index_key.as_slice(), 0u8)?;
                    legacy_rows.insert(row.ordinal, seq)?;
                }

                if settings_migrated {
                    let mut preferences_table = txn.open_table(PREFERENCES)?;
                    write_pref_row(
                        &mut preferences_table,
                        "background",
                        &preferences.background,
                        import_now_ms,
                    )?;
                    write_pref_row(
                        &mut preferences_table,
                        "dim",
                        &preferences.dim,
                        import_now_ms,
                    )?;
                    write_pref_row(
                        &mut preferences_table,
                        "closeAction",
                        &preferences.close_action,
                        import_now_ms,
                    )?;
                    write_pref_row(
                        &mut preferences_table,
                        "window",
                        &preferences.window,
                        import_now_ms,
                    )?;
                }

                let mut runs = txn.open_table(LEGACY_RUNS)?;
                runs.insert(run_id, encoded_report.as_str())?;

                let next_run_text = run_id
                    .checked_add(1)
                    .ok_or_else(|| StorageError::Corrupted("legacy run id exhausted".to_owned()))?
                    .to_string();
                let next_seq_text = next_seq.to_string();
                let marker_text = run_id.to_string();
                meta.insert(META_NEXT_LEGACY_RUN_ID, next_run_text.as_str())?;
                meta.insert(META_NEXT_MESSAGE_SEQ, next_seq_text.as_str())?;
                meta.insert(META_LEGACY_IMPORT_V1, marker_text.as_str())?;
            }
            txn.commit()?;

            // The database transaction is already durable. Report publication is
            // best-effort and must never turn a successful one-time migration
            // into an Err that would make a retry look like a skipped import.
            if let Ok(report_bytes) = serde_json::to_vec_pretty(&report) {
                let _ = atomic_write(&report_path, &report_bytes);
            }
            Ok(LegacyImportOutcome::Imported(report))
        })();

        result
    }
}

// Keep unused imports checked by the compiler while this module shares codec
// helpers with later job migration work.
#[allow(dead_code)]
fn _unused_marker(_: &PrefRow, _: &PathBuf) -> Option<usize> {
    let _ = part_key("", 1).ok();
    let _ = format_naive_timestamp;
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    type SnapshotRow = Result<(u64, Vec<String>), (u64, &'static str)>;

    fn snapshot(items: Vec<CsvItem>) -> Vec<SnapshotRow> {
        items
            .into_iter()
            .map(|item| match item {
                CsvItem::Record(record) => Ok((record.line_no, record.fields)),
                CsvItem::Error { line_no, code } => Err((line_no, code)),
            })
            .collect()
    }

    fn row(line_no: u64, fields: &[&str]) -> SnapshotRow {
        Ok((line_no, fields.iter().map(|s| (*s).to_string()).collect()))
    }

    #[test]
    fn closed_multiline_quoted_field_stays_single_record() {
        let input = "h1,h2,h3\na,\"l1\r\nl2\nl3\rl4\",c\nd,e,f\n";
        assert_eq!(
            snapshot(parse_csv_records(input)),
            vec![
                row(1, &["h1", "h2", "h3"]),
                row(2, &["a", "l1\r\nl2\nl3\rl4", "c"]),
                row(6, &["d", "e", "f"]),
            ]
        );
    }

    #[test]
    fn unclosed_quote_on_middle_line_recovers_next_row() {
        let input = "h1,h2,h3\n\"bad,1,2\nok,3,4\n";
        assert_eq!(
            snapshot(parse_csv_records(input)),
            vec![
                row(1, &["h1", "h2", "h3"]),
                Err((2, "UNCLOSED_QUOTE")),
                row(3, &["ok", "3", "4"]),
            ]
        );

        let mid_col = "a,\"bad\nok,2\n";
        assert_eq!(
            snapshot(parse_csv_records(mid_col)),
            vec![Err((1, "UNCLOSED_QUOTE")), row(2, &["ok", "2"])]
        );
    }

    #[test]
    fn unclosed_quote_on_last_line_emits_only_error() {
        assert_eq!(
            snapshot(parse_csv_records("\"dangling")),
            vec![Err((1, "UNCLOSED_QUOTE"))]
        );
        assert_eq!(
            snapshot(parse_csv_records("ok,1\n\"dangling")),
            vec![row(1, &["ok", "1"]), Err((2, "UNCLOSED_QUOTE"))]
        );
        assert_eq!(
            snapshot(parse_csv_records("\"\r\n")),
            vec![Err((1, "UNCLOSED_QUOTE"))]
        );
    }

    #[test]
    fn unclosed_quote_recovery_handles_crlf_cr_and_lf() {
        for &eol in &["\r\n", "\r", "\n"] {
            let input = format!("h1,h2{}\"bad,1{}ok,2{}", eol, eol, eol);
            assert_eq!(
                snapshot(parse_csv_records(&input)),
                vec![
                    row(1, &["h1", "h2"]),
                    Err((2, "UNCLOSED_QUOTE")),
                    row(3, &["ok", "2"]),
                ],
                "failed for eol={:?}",
                eol
            );
        }
    }

    #[test]
    fn multiple_malformed_lines_recover_later_valid_rows() {
        let cascaded = "\"bad1\n\"bad2\n\"bad3\nok,1\n";
        assert_eq!(
            snapshot(parse_csv_records(cascaded)),
            vec![
                Err((1, "INVALID_AFTER_QUOTE")),
                Err((3, "UNCLOSED_QUOTE")),
                row(4, &["ok", "1"]),
            ]
        );

        let multiline_then_unclosed = "\"ok1\nok2\",\"unclosed\nnext,row\n";
        assert_eq!(
            snapshot(parse_csv_records(multiline_then_unclosed)),
            vec![
                Err((1, "UNCLOSED_QUOTE")),
                Err((2, "INVALID_QUOTE")),
                row(3, &["next", "row"]),
            ]
        );

        let invalid_then_unclosed = "a\"bad\n\"unclosed\nok,2\n";
        assert_eq!(
            snapshot(parse_csv_records(invalid_then_unclosed)),
            vec![
                Err((1, "INVALID_QUOTE")),
                Err((2, "UNCLOSED_QUOTE")),
                row(3, &["ok", "2"]),
            ]
        );
    }

    #[test]
    fn valid_quoting_whitespace_and_invalid_after_quote() {
        let valid = "\"a\"\"b,c\" \t ,d\t,\"e\"  \n";
        assert_eq!(
            snapshot(parse_csv_records(valid)),
            vec![row(1, &["a\"b,c", "d\t", "e"])]
        );

        let bad_after_quote = "\"bad\"x,1\na,b,c,d\n";
        assert_eq!(
            snapshot(parse_csv_records(bad_after_quote)),
            vec![
                Err((1, "INVALID_AFTER_QUOTE")),
                row(2, &["a", "b", "c", "d"]),
            ]
        );
    }
}
