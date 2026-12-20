use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sms_core::{
    Body, InboundMessage, JobStatus, MarkReadRequest, MessageId, OutboundJobDraft, PartStatus,
    Peer, RequestId,
};
use sms_storage::{
    JobTransition, LegacyImportOptions, LegacyImportOutcome, PartTransition, PartsTransition,
    RedbStore,
};

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(tag: &str) -> TempDir {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("sms-storage-test-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    TempDir(path)
}

fn inbound(
    id: &str,
    device_id: &str,
    peer: &str,
    body: &str,
    at_ms: i64,
    cached: bool,
) -> InboundMessage {
    InboundMessage {
        id: MessageId::new(id),
        device_msg_id: device_id.to_owned(),
        peer: Peer::new(peer),
        body: Body::new(body),
        received_at: chrono::DateTime::from_timestamp_millis(at_ms).unwrap(),
        device_cached: cached,
        device_meta_time: None,
        repaired: false,
    }
}

#[test]
fn inbound_is_atomic_idempotent_and_ordered() {
    let dir = temp_dir("inbound");
    let db = dir.0.join("data").join("sms.db");
    let store = RedbStore::open(&db).unwrap();

    let first = store
        .apply_inbound(inbound(
            "m1",
            "dev-1",
            "10000000000",
            "first",
            1_700_000_000_000,
            false,
        ))
        .unwrap();
    assert!(first.inserted);
    assert_eq!(first.message.as_ref().unwrap().seq, 1);
    assert_eq!(first.conversation.as_ref().unwrap().unread_count.get(), 1);

    // Replaying the same device id (live/cached) is an immutable no-op.
    let duplicate = store
        .apply_inbound(inbound(
            "m1-other",
            "dev-1",
            "10000000000",
            "changed",
            1_700_000_001_000,
            true,
        ))
        .unwrap();
    assert!(!duplicate.inserted);
    assert!(duplicate.message.is_none());
    assert!(store
        .apply_inbound(inbound(
            "m1",
            "dev-other",
            "10000000000",
            "changed",
            1_700_000_001_000,
            false
        ))
        .is_err());

    store
        .apply_inbound(inbound(
            "m2",
            "dev-2",
            "10000000001",
            "other peer",
            1_700_000_002_000,
            false,
        ))
        .unwrap();
    store
        .apply_inbound(inbound(
            "m3",
            "dev-3",
            "10000000000",
            "line1\nline2 \"quoted\", comma",
            1_700_000_003_000,
            false,
        ))
        .unwrap();

    let snap = store.snapshot().unwrap();
    assert_eq!(snap.stats.messages, 3);
    assert_eq!(snap.stats.conversations, 2);
    assert_eq!(snap.stats.unread, 3);
    let top = &snap.conversations[0];
    assert_eq!(top.peer.as_str(), "10000000000");
    assert_eq!(top.unread_count.get(), 2);
    assert!(top.preview.starts_with("line1 line2"));

    let all = store
        .messages_list(&Peer::new("10000000000"), None, Some(50))
        .unwrap();
    assert_eq!(
        all.items.iter().map(|m| m.seq.as_str()).collect::<Vec<_>>(),
        vec!["1", "3"]
    );
    assert_eq!(all.items[1].body.as_str(), "line1\nline2 \"quoted\", comma");
    let older = store
        .messages_list(&Peer::new("10000000000"), Some(3), Some(50))
        .unwrap();
    assert_eq!(older.items.len(), 1);
    assert_eq!(older.items[0].seq, "1");
    assert_eq!(older.next_before_id, None);

    let search = store.search_conversations("quoted", None).unwrap();
    assert_eq!(
        search.peers.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
        vec!["10000000000"]
    );
    assert!(store
        .search_conversations(".*[]%_?", None)
        .unwrap()
        .peers
        .is_empty());
    let by_peer = store.search_conversations("0000001", None).unwrap();
    assert_eq!(
        by_peer.peers.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
        vec!["10000000001"]
    );

    let mark = store
        .mark_read(MarkReadRequest {
            peer: Peer::new("10000000000"),
            through_seq: Some(1),
        })
        .unwrap();
    assert!(mark.changed);
    assert_eq!(mark.unread_count.get(), 1);
    assert_eq!(
        store
            .conversation(&Peer::new("10000000000"))
            .unwrap()
            .unwrap()
            .unread_count
            .get(),
        1
    );
    let none = store
        .mark_read(MarkReadRequest {
            peer: Peer::new("10000000000"),
            through_seq: Some(1),
        })
        .unwrap();
    assert!(!none.changed);
    drop(store);

    // Durable reopen preserves rows, idempotency keys, read state and preferences.
    let reopened = RedbStore::open(&db).unwrap();
    assert_eq!(
        reopened.snapshot().unwrap().stats,
        snap.stats.stats_with_unread(2)
    );
    assert!(
        !reopened
            .apply_inbound(inbound(
                "m1",
                "dev-1",
                "10000000000",
                "first",
                1_700_000_000_000,
                false
            ))
            .unwrap()
            .inserted
    );
}

trait StatsAdjust {
    fn stats_with_unread(self, unread: u64) -> Self;
}
impl StatsAdjust for sms_core::SnapshotStats {
    fn stats_with_unread(mut self, unread: u64) -> Self {
        self.unread = unread;
        self
    }
}

#[test]
fn preferences_are_whitelisted_and_persistent() {
    let dir = temp_dir("prefs");
    let db = dir.0.join("sms.db");
    let store = RedbStore::open(&db).unwrap();
    let updated = store
        .update_preferences(&sms_core::PreferencesPatch {
            background: Some("aurora".to_owned()),
            dim: Some(sms_core::DimLevel::Weak),
            close_action: Some(sms_core::CloseAction::Minimize),
            window: Some(sms_core::WindowBounds {
                w: 1384,
                h: 917,
                l: 20,
                t: 30,
            }),
        })
        .unwrap();
    assert_eq!(updated.background, "aurora");
    assert!(store
        .update_preferences(&sms_core::PreferencesPatch {
            window: Some(sms_core::WindowBounds {
                w: 10,
                h: 10,
                l: 0,
                t: 0
            }),
            ..Default::default()
        })
        .is_err());
    drop(store);
    let reopened = RedbStore::open(&db).unwrap();
    let prefs = reopened.preferences().unwrap();
    assert_eq!(prefs.background, "aurora");
    assert_eq!(prefs.dim, sms_core::DimLevel::Weak);
    assert_eq!(prefs.close_action, sms_core::CloseAction::Minimize);
    assert_eq!(prefs.window.unwrap().w, 1384);
}

#[test]
fn compatibility_export_matches_legacy_encoding_and_escaping() {
    let dir = temp_dir("export");
    let store = RedbStore::open(dir.0.join("db").join("sms.db")).unwrap();
    store
        .apply_inbound(inbound(
            "e1",
            "ed1",
            "10000000000",
            "第一行\n第二行 \"引号\", 逗号 😀",
            1_700_000_000_000,
            false,
        ))
        .unwrap();
    let csv = store.render_compatibility_csv().unwrap();
    assert!(!csv.starts_with(&[0xEF, 0xBB, 0xBF]));
    let csv_text = std::str::from_utf8(&csv).unwrap();
    assert!(csv_text.starts_with("时间,来信号码,内容\r\n"));
    assert!(csv_text.contains("\"10000000000\",\"第一行 第二行 \"\"引号\"\", 逗号 😀\",\"in\"\r\n"));
    let txt = store.render_compatibility_txt().unwrap();
    assert!(txt.starts_with(&[0xEF, 0xBB, 0xBF]));
    let txt_text = std::str::from_utf8(&txt[3..]).unwrap();
    assert!(txt_text.contains("] 10000000000\r\n第一行\n第二行 \"引号\", 逗号 😀\r\n\r\n"));
    let out = dir.0.join("exports");
    store.export_compatibility_to_dir(&out).unwrap();
    assert_eq!(fs::read(out.join("sms.csv")).unwrap(), csv);
    assert_eq!(fs::read(out.join("sms.txt")).unwrap(), txt);
}

#[test]
fn legacy_fixture_import_is_read_only_and_skips_rerun() {
    let dir = temp_dir("legacy");
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/legacy");
    let before_csv = fs::read(source.join("sms.csv")).unwrap();
    let before_seen = fs::read(source.join("app").join("seen_ids.txt")).unwrap();
    let db_path = dir.0.join("new").join("sms.db");
    let store = RedbStore::open(&db_path).unwrap();
    let mut options = LegacyImportOptions::new(&source);
    options.report_path = Some(dir.0.join("new").join("migration-report.json"));
    let imported = store.import_legacy(&options).unwrap();
    let report = match imported {
        LegacyImportOutcome::Imported(report) => report,
        other => panic!("expected import, got {other:?}"),
    };
    assert!(report.imported_messages > 0);
    assert!(report.imported_inbound > 0);
    assert!(report.imported_outbound > 0);
    assert!(report.imported_seen_ids > 0);
    assert!(!report.rejected.is_empty());
    assert_eq!(fs::read(source.join("sms.csv")).unwrap(), before_csv);
    assert_eq!(
        fs::read(source.join("app").join("seen_ids.txt")).unwrap(),
        before_seen
    );
    let snapshot = store.snapshot().unwrap();
    assert_eq!(snapshot.stats.messages, report.imported_messages);
    assert_eq!(snapshot.stats.unread, 0);
    assert_eq!(
        snapshot.preferences.close_action,
        sms_core::CloseAction::Minimize
    );
    assert!(
        store.import_legacy(&options).unwrap()
            == LegacyImportOutcome::SkippedAlreadyImported {
                run_id: report.run_id
            }
    );
    drop(store);
    let reopened = RedbStore::open(&db_path).unwrap();
    assert_eq!(
        reopened.snapshot().unwrap().stats.messages,
        report.imported_messages
    );
}

fn dir_entries(path: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn csv_rows(csv: &[u8]) -> Vec<&str> {
    assert!(!csv.starts_with(&[0xEF, 0xBB, 0xBF]));
    std::str::from_utf8(csv)
        .unwrap()
        .strip_prefix("时间,来信号码,内容\r\n")
        .unwrap()
        .strip_suffix("\r\n")
        .unwrap()
        .split("\r\n")
        .collect()
}

#[test]
fn compatibility_export_empty_store_writes_headers_only() {
    let dir = temp_dir("export-empty");
    let store = RedbStore::open(dir.0.join("db").join("sms.db")).unwrap();

    let csv = store.render_compatibility_csv().unwrap();
    assert_eq!(csv, "时间,来信号码,内容\r\n".as_bytes());

    let txt = store.render_compatibility_txt().unwrap();
    assert_eq!(txt, vec![0xEF, 0xBB, 0xBF]);
}

#[test]
fn compatibility_export_orders_by_seq_and_preserves_txt() {
    let dir = temp_dir("export-multi");
    let store = RedbStore::open(dir.0.join("db").join("sms.db")).unwrap();

    let r1 = store
        .apply_inbound(inbound(
            "m1",
            "d1",
            "90000000002",
            "cr\ronly \"q\", c",
            1_700_000_240_000,
            false,
        ))
        .unwrap();
    let r2 = store
        .apply_inbound(inbound(
            "m2",
            "d2",
            "1\r2\n\"3\",4\r\n5",
            "lf\nonly",
            1_700_000_000_000,
            false,
        ))
        .unwrap();
    let r3 = store
        .apply_inbound(inbound(
            "m3",
            "d3",
            "50000000001",
            "a\nb\rc\r\n\"d\", 😀",
            1_700_000_120_000,
            false,
        ))
        .unwrap();
    assert_eq!(r1.message.as_ref().unwrap().seq, 1);
    assert_eq!(r2.message.as_ref().unwrap().seq, 2);
    assert_eq!(r3.message.as_ref().unwrap().seq, 3);

    let csv = store.render_compatibility_csv().unwrap();
    let rows = csv_rows(&csv);
    let expected_tails = [
        "\"90000000002\",\"cr only \"\"q\"\", c\",\"in\"",
        "\"1 2 \"\"3\"\",4  5\",\"lf only\",\"in\"",
        "\"50000000001\",\"a b c  \"\"d\"\", 😀\",\"in\"",
    ];
    assert_eq!(rows.len(), expected_tails.len());
    let mut times = Vec::with_capacity(3);
    for (row, &expected_tail) in rows.iter().zip(&expected_tails) {
        let (time, tail) = row.split_once(',').unwrap();
        assert!(!time.is_empty() && !time.contains('\r') && !time.contains('\n'));
        assert_eq!(tail, expected_tail);
        times.push(time);
    }
    assert!(times[0] != times[1] && times[1] != times[2] && times[0] != times[2]);

    let txt = store.render_compatibility_txt().unwrap();
    assert!(txt.starts_with(&[0xEF, 0xBB, 0xBF]));
    let expected_txt = [
        format!("[{}] 90000000002\r\ncr\ronly \"q\", c\r\n\r\n", times[0]),
        format!("[{}] 1\r2\n\"3\",4\r\n5\r\nlf\nonly\r\n\r\n", times[1]),
        format!("[{}] 50000000001\r\na\nb\rc\r\n\"d\", 😀\r\n\r\n", times[2]),
    ]
    .concat();
    assert_eq!(std::str::from_utf8(&txt[3..]).unwrap(), expected_txt);
}

#[test]
fn compatibility_export_formats_legacy_outbound_rows() {
    let dir = temp_dir("export-outbound");
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/legacy");
    let store = RedbStore::open(dir.0.join("db").join("sms.db")).unwrap();
    let report = match store
        .import_legacy(&LegacyImportOptions::new(&source))
        .unwrap()
    {
        LegacyImportOutcome::Imported(report) => report,
        other => panic!("expected import, got {other:?}"),
    };
    assert!(report.imported_outbound > 0);
    let csv = store.render_compatibility_csv().unwrap();
    let rows = csv_rows(&csv);
    assert_eq!(rows.len(), report.imported_messages as usize);
    let in_count = rows.iter().filter(|row| row.ends_with(",\"in\"")).count();
    assert_eq!(in_count, report.imported_inbound as usize);
    let out_dirs: Vec<&str> = rows
        .iter()
        .filter_map(|row| row.rsplit_once(',').map(|(_, d)| d))
        .filter(|d| *d != "\"in\"")
        .collect();
    assert_eq!(out_dirs.len(), report.imported_outbound as usize);
    let out_dir = out_dirs[0];
    assert_eq!(out_dir, "\"out\"");
    assert!(out_dirs.iter().all(|d| *d == out_dir));
}

#[test]
fn compatibility_export_creates_nested_dir_and_replaces_sentinels() {
    let dir = temp_dir("export-replace");
    let store = RedbStore::open(dir.0.join("db").join("sms.db")).unwrap();
    store
        .apply_inbound(inbound(
            "p1",
            "pd1",
            "10000000000",
            "alpha",
            1_700_000_000_000,
            false,
        ))
        .unwrap();
    let csv = store.render_compatibility_csv().unwrap();
    let txt = store.render_compatibility_txt().unwrap();

    let nested = dir.0.join("nested").join("deep").join("exports");
    assert!(!nested.exists());
    store.export_compatibility_to_dir(&nested).unwrap();
    assert_eq!(fs::read(nested.join("sms.csv")).unwrap(), csv);
    assert_eq!(fs::read(nested.join("sms.txt")).unwrap(), txt);
    assert_eq!(dir_entries(&nested), vec!["sms.csv", "sms.txt"]);

    let single = dir.0.join("single");
    fs::create_dir(&single).unwrap();
    let csv_target = single.join("sms.csv");
    let txt_target = single.join("sms.txt");
    fs::write(&csv_target, b"old-csv-sentinel").unwrap();
    fs::write(&txt_target, b"old-txt-sentinel").unwrap();
    store.export_compatibility_csv(&csv_target).unwrap();
    assert_eq!(fs::read(&csv_target).unwrap(), csv);
    assert_eq!(fs::read(&txt_target).unwrap(), b"old-txt-sentinel");
    store.export_compatibility_txt(&txt_target).unwrap();
    assert_eq!(fs::read(&txt_target).unwrap(), txt);
    assert_eq!(dir_entries(&single), vec!["sms.csv", "sms.txt"]);
}

#[test]
fn compatibility_export_failure_leaves_targets_and_no_temp_files() {
    let dir = temp_dir("export-fail");
    let store = RedbStore::open(dir.0.join("db").join("sms.db")).unwrap();

    let missing = dir.0.join("missing");
    assert!(store
        .export_compatibility_csv(&missing.join("sms.csv"))
        .is_err());
    assert!(store
        .export_compatibility_txt(&missing.join("sms.txt"))
        .is_err());
    assert!(!missing.exists());
    assert_eq!(dir_entries(&dir.0), vec!["db"]);

    let out = dir.0.join("out");
    fs::create_dir(&out).unwrap();
    let csv_as_dir = out.join("sms.csv");
    fs::create_dir(&csv_as_dir).unwrap();
    fs::write(csv_as_dir.join("keep"), b"dir-sentinel").unwrap();
    let txt_target = out.join("sms.txt");
    fs::write(&txt_target, b"txt-sentinel").unwrap();

    assert!(store.export_compatibility_csv(&csv_as_dir).is_err());
    assert!(store
        .export_compatibility(&csv_as_dir, &txt_target)
        .is_err());
    assert!(store.export_compatibility_to_dir(&txt_target).is_err());
    assert!(csv_as_dir.is_dir());
    assert_eq!(fs::read(csv_as_dir.join("keep")).unwrap(), b"dir-sentinel");
    assert_eq!(fs::read(&txt_target).unwrap(), b"txt-sentinel");
    assert_eq!(dir_entries(&out), vec!["sms.csv", "sms.txt"]);
    assert_eq!(dir_entries(&csv_as_dir), vec!["keep"]);
}

#[test]
fn outbound_job_transitions_are_guarded_idempotent_and_persisted() {
    let dir = temp_dir("job-transitions");
    let db = dir.0.join("db").join("sms.db");
    let store = RedbStore::open(&db).unwrap();
    let request = RequestId::new("req-g1-state");
    let draft = OutboundJobDraft {
        request_id: request.clone(),
        peer: Peer::new("10086"),
        body: Body::new("test only"),
        parts: vec![Body::new("test only")],
        notice_version: 1,
        quote_fingerprint: "fp".to_owned(),
        confirmed_at_ms: 1,
    };
    assert!(store.create_outbound_job(draft).unwrap().created);
    let step = |expected: JobStatus,
                next: JobStatus,
                part: Option<PartStatus>,
                rf: Option<i64>,
                err: Option<&str>| {
        store
            .transition_outbound_job(JobTransition {
                request_id: request.clone(),
                expected: vec![expected],
                next,
                part_status: part,
                device_msg_ref: rf,
                error_code: err.map(str::to_owned),
            })
            .unwrap()
    };
    let a = step(
        JobStatus::Queued,
        JobStatus::InFlight,
        Some(PartStatus::SentToDevice),
        None,
        None,
    );
    assert_eq!(
        (a.status, a.parts[0].status),
        (JobStatus::InFlight, PartStatus::SentToDevice)
    );
    let b = step(
        JobStatus::InFlight,
        JobStatus::DeviceAccepted,
        Some(PartStatus::DeviceAccepted),
        Some(49),
        None,
    );
    assert_eq!(b.parts[0].device_msg_ref, Some(49));
    // A stale expected state cannot overwrite a newer state.
    assert!(store
        .transition_outbound_job(JobTransition {
            request_id: request.clone(),
            expected: vec![JobStatus::Queued],
            next: JobStatus::Submitted,
            part_status: None,
            device_msg_ref: None,
            error_code: None,
        })
        .is_err());
    let c = step(
        JobStatus::DeviceAccepted,
        JobStatus::Submitted,
        None,
        None,
        None,
    );
    assert_eq!(c.status, JobStatus::Submitted);
    let d = step(
        JobStatus::Submitted,
        JobStatus::Delivered,
        Some(PartStatus::Delivered),
        None,
        None,
    );
    assert_eq!(
        (d.status, d.parts[0].status),
        (JobStatus::Delivered, PartStatus::Delivered)
    );
    // Replaying the same target is idempotent; terminal states are immutable.
    let same = store
        .transition_outbound_job(JobTransition {
            request_id: request.clone(),
            expected: vec![],
            next: JobStatus::Delivered,
            part_status: Some(PartStatus::Failed),
            device_msg_ref: None,
            error_code: Some("BAD".to_owned()),
        })
        .unwrap();
    assert_eq!(same, d);
    assert!(store
        .transition_outbound_job(JobTransition {
            request_id: request.clone(),
            expected: vec![JobStatus::Delivered],
            next: JobStatus::Failed,
            part_status: None,
            device_msg_ref: None,
            error_code: Some("BAD".to_owned()),
        })
        .is_err());
    assert!(store
        .transition_outbound_job(JobTransition {
            request_id: request.clone(),
            expected: vec![JobStatus::Delivered],
            next: JobStatus::Unknown,
            part_status: None,
            device_msg_ref: None,
            error_code: None,
        })
        .is_err());
    assert_eq!(store.get_job(&request).unwrap().unwrap(), d);
    drop(store);
    assert_eq!(
        RedbStore::open(&db)
            .unwrap()
            .get_job(&request)
            .unwrap()
            .unwrap(),
        d
    );
}

#[test]
fn multipart_receipts_update_each_part_and_partial_failure_atomically() {
    let dir = temp_dir("multipart-transitions");
    let store = RedbStore::open(dir.0.join("db").join("sms.db")).unwrap();
    let request = RequestId::new("req-multipart");
    store
        .create_outbound_job(OutboundJobDraft {
            request_id: request.clone(),
            peer: Peer::new("10086"),
            body: Body::new("中文长短信测试"),
            parts: vec![
                Body::new("中文长短信"),
                Body::new("测试正文"),
                Body::new("第三片"),
            ],
            notice_version: 1,
            quote_fingerprint: "fpm".to_owned(),
            confirmed_at_ms: 1,
        })
        .unwrap();
    let all = |expected: PartStatus, next: PartStatus| {
        (1..=3)
            .map(|part_no| PartTransition {
                part_no,
                expected: vec![expected],
                next,
                device_msg_ref: None,
                error_code: None,
            })
            .collect::<Vec<_>>()
    };
    let batch = |expected_job, next_job, parts, err: Option<&str>| {
        store
            .transition_outbound_parts(PartsTransition {
                request_id: request.clone(),
                expected_job: vec![expected_job],
                next_job,
                parts,
                error_code: err.map(str::to_owned),
            })
            .unwrap()
    };
    let inflight = batch(
        JobStatus::Queued,
        JobStatus::InFlight,
        all(PartStatus::Pending, PartStatus::SentToDevice),
        None,
    );
    assert!(inflight
        .parts
        .iter()
        .all(|p| p.status == PartStatus::SentToDevice));
    let accepted = batch(
        JobStatus::InFlight,
        JobStatus::DeviceAccepted,
        all(PartStatus::SentToDevice, PartStatus::DeviceAccepted),
        None,
    );
    assert!(accepted
        .parts
        .iter()
        .all(|p| p.status == PartStatus::DeviceAccepted));
    let submitted = batch(
        JobStatus::DeviceAccepted,
        JobStatus::Submitted,
        all(PartStatus::DeviceAccepted, PartStatus::Submitted),
        None,
    );
    assert_eq!(submitted.status, JobStatus::Submitted);
    let one = |part_no, next, rf: Option<i64>, err: Option<&str>| PartTransition {
        part_no,
        expected: vec![PartStatus::Submitted],
        next,
        device_msg_ref: rf,
        error_code: err.map(str::to_owned),
    };
    let after1 = batch(
        JobStatus::Submitted,
        JobStatus::Submitted,
        vec![one(1, PartStatus::Delivered, Some(52), None)],
        None,
    );
    assert_eq!(after1.parts[0].status, PartStatus::Delivered);
    assert_eq!(after1.status, JobStatus::Submitted);
    let after2 = batch(
        JobStatus::Submitted,
        JobStatus::Submitted,
        vec![one(2, PartStatus::Failed, Some(53), Some("REPORT_32"))],
        None,
    );
    assert_eq!(after2.parts[1].status, PartStatus::Failed);
    let partial = batch(
        JobStatus::Submitted,
        JobStatus::PartialFailed,
        vec![one(3, PartStatus::Delivered, Some(54), None)],
        None,
    );
    assert_eq!(partial.status, JobStatus::PartialFailed);
    assert_eq!(
        partial.parts.iter().map(|p| p.status).collect::<Vec<_>>(),
        vec![
            PartStatus::Delivered,
            PartStatus::Failed,
            PartStatus::Delivered
        ]
    );
    assert_eq!(
        partial
            .parts
            .iter()
            .map(|p| p.device_msg_ref)
            .collect::<Vec<_>>(),
        vec![Some(52), Some(53), Some(54)]
    );
    // Replaying a delivered part does not overwrite its reference or siblings.
    let replay = store
        .transition_outbound_parts(PartsTransition {
            request_id: request.clone(),
            expected_job: vec![],
            next_job: JobStatus::PartialFailed,
            error_code: None,
            parts: vec![PartTransition {
                part_no: 1,
                expected: vec![],
                next: PartStatus::Delivered,
                device_msg_ref: Some(99),
                error_code: None,
            }],
        })
        .unwrap();
    assert_eq!(replay, partial);
    assert!(store
        .transition_outbound_parts(PartsTransition {
            request_id: request.clone(),
            expected_job: vec![JobStatus::PartialFailed],
            next_job: JobStatus::Delivered,
            error_code: None,
            parts: vec![one(2, PartStatus::Delivered, None, None)],
        })
        .is_err());
    drop(store);
    let reopened = RedbStore::open(dir.0.join("db").join("sms.db")).unwrap();
    assert_eq!(reopened.get_job(&request).unwrap().unwrap(), partial);
}
