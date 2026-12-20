//! Pure-Rust redb-backed persistent store.
//!
//! SQLite WAL is replaced by redb's copy-on-write B-tree with ACID
//! transactions, MVCC readers and crash-safe commits. Relational constraints
//! from the architecture schema are enforced transactionally in this module:
//! unique public/device ids, unique legacy row numbers, job/part referential
//! integrity and job request-id idempotency/conflict checks.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata};
use sms_core::{
    make_preview, Clock, CloseAction, Conversation, ConversationDto, ConversationsSearchParams,
    ConversationsSearchResult, DimLevel, InboundMessage, InboundWrite, JobStatus, JobView,
    LocalTimezone, MarkReadRequest, MarkReadResult, MessageStore, MessagesListResult,
    OutboundJobDraft, PartStatus, Peer, Preferences, PreferencesPatch, RequestId, SendChannel,
    SnapshotStats, SystemClock, UnreadCount, WindowBounds, DEFAULT_MESSAGE_PAGE_LIMIT,
    MAX_MESSAGE_PAGE_LIMIT, MAX_SEARCH_LIMIT,
};

use crate::codec::{
    datetime_from_ms, decode_json, decode_peer_key, encode_json, part_key, peer_bounds, peer_key,
    JobRecord, MessageRecord, PartRecord, PrefRow, SeenRecord, DEVICE_IDS, JOBS, LEGACY_ROWS,
    LEGACY_RUNS, MESSAGES, META, META_NEXT_LEGACY_RUN_ID, META_NEXT_MESSAGE_SEQ,
    META_SCHEMA_VERSION, PARTS, PEER_INDEX, PREFERENCES, PUBLIC_IDS, SCHEMA_MIGRATIONS,
    SCHEMA_VERSION, SEEN,
};
use crate::error::{StorageError, StorageResult};
use crate::timezone::SystemLocalTimezone;

const PREF_KEYS: [&str; 4] = ["background", "dim", "closeAction", "window"];

/// Guarded outbound-job progress update. Callers supply the states they expect
/// so a stale worker cannot overwrite a newer settlement. Re-applying the same
/// target state is idempotent and returns the stored view unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobTransition {
    pub request_id: RequestId,
    pub expected: Vec<JobStatus>,
    pub next: JobStatus,
    pub part_status: Option<PartStatus>,
    pub device_msg_ref: Option<i64>,
    pub error_code: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartTransition {
    pub part_no: u32,
    pub expected: Vec<PartStatus>,
    pub next: PartStatus,
    pub device_msg_ref: Option<i64>,
    pub error_code: Option<String>,
}

/// Atomic multi-part progress update with an explicit aggregate target state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartsTransition {
    pub request_id: RequestId,
    pub expected_job: Vec<JobStatus>,
    pub next_job: JobStatus,
    pub error_code: Option<String>,
    pub parts: Vec<PartTransition>,
}

/// Snapshot data owned by storage; runtime adds daemon identity/revision/
/// connection/capabilities to form `sms_core::AppSnapshot`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreSnapshot {
    pub schema_version: u32,
    pub conversations: Vec<ConversationDto>,
    pub stats: SnapshotStats,
    pub preferences: Preferences,
    pub pending_job_ids: Vec<RequestId>,
}

/// Result of idempotent outbound-job persistence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobCreateOutcome {
    pub job: JobView,
    /// `true` when this call inserted the job; `false` when an identical
    /// request was already stored and returned unchanged.
    pub created: bool,
}

/// Persistent store facade used by the daemon.
pub struct RedbStore {
    pub(crate) db: Database,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) timezone: Arc<dyn LocalTimezone>,
    pub(crate) data_dir: PathBuf,
    pub(crate) write_lock: Mutex<()>,
}

impl RedbStore {
    /// Open/create a database with system clock/timezone.
    pub fn open(path: impl AsRef<Path>) -> StorageResult<Self> {
        Self::open_with(
            path,
            Arc::new(SystemClock::new()),
            Arc::new(SystemLocalTimezone::new()),
        )
    }

    /// Open/create with an injected clock (deterministic tests/runtime).
    pub fn open_with_clock(path: impl AsRef<Path>, clock: Arc<dyn Clock>) -> StorageResult<Self> {
        Self::open_with(path, clock, Arc::new(SystemLocalTimezone::new()))
    }

    /// Open/create with injected clock and local-time converter.
    pub fn open_with(
        path: impl AsRef<Path>,
        clock: Arc<dyn Clock>,
        timezone: Arc<dyn LocalTimezone>,
    ) -> StorageResult<Self> {
        let db_path = path.as_ref().to_path_buf();
        let data_dir = match db_path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                fs::create_dir_all(parent)?;
                parent.to_path_buf()
            }
            _ => {
                fs::create_dir_all(".")?;
                PathBuf::from(".")
            }
        };
        let mut builder = Database::builder();
        builder.set_check_integrity_on_open(true);
        let db = builder.create(&db_path)?;
        let store = Self {
            db,
            clock,
            timezone,
            data_dir,
            write_lock: Mutex::new(()),
        };
        store.init_schema()?;
        Ok(store)
    }

    pub(crate) fn lock_writes(&self) -> MutexGuard<'_, ()> {
        self.write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn init_schema(&self) -> StorageResult<()> {
        let _guard = self.lock_writes();
        let now_ms = self.clock.now_unix_ms();
        let txn = self.db.begin_write()?;
        {
            let mut schema_table = txn.open_table(SCHEMA_MIGRATIONS)?;
            let mut highest = 0u64;
            for entry in schema_table.iter()? {
                let (key, _) = entry?;
                highest = highest.max(key.value());
            }
            if highest > u64::from(SCHEMA_VERSION) {
                return Err(StorageError::UnsupportedSchema {
                    found: u32::try_from(highest).unwrap_or(u32::MAX),
                    supported: SCHEMA_VERSION,
                });
            }
            if highest == 0 {
                schema_table.insert(
                    u64::from(SCHEMA_VERSION),
                    u64::try_from(now_ms).unwrap_or(0),
                )?;
            }
            drop(schema_table);

            let mut meta = txn.open_table(META)?;
            if meta.get(META_SCHEMA_VERSION)?.is_none() {
                meta.insert(META_SCHEMA_VERSION, SCHEMA_VERSION.to_string().as_str())?;
            }
            if meta.get(META_NEXT_MESSAGE_SEQ)?.is_none() {
                meta.insert(META_NEXT_MESSAGE_SEQ, "1")?;
            }
            if meta.get(META_NEXT_LEGACY_RUN_ID)?.is_none() {
                meta.insert(META_NEXT_LEGACY_RUN_ID, "1")?;
            }
            drop(meta);

            // Materialise every table in one migration transaction.
            let _ = txn.open_table(SEEN)?;
            let _ = txn.open_table(MESSAGES)?;
            let _ = txn.open_table(PUBLIC_IDS)?;
            let _ = txn.open_table(DEVICE_IDS)?;
            let _ = txn.open_table(PEER_INDEX)?;
            let _ = txn.open_table(LEGACY_ROWS)?;
            let _ = txn.open_table(PREFERENCES)?;
            let _ = txn.open_table(JOBS)?;
            let _ = txn.open_table(PARTS)?;
            let _ = txn.open_table(LEGACY_RUNS)?;
        }
        txn.commit()?;
        Ok(())
    }

    fn aggregate_conversations(
        &self,
        txn: &redb::ReadTransaction,
    ) -> StorageResult<(Vec<ConversationDto>, SnapshotStats)> {
        let index = txn.open_table(PEER_INDEX)?;
        let messages = txn.open_table(MESSAGES)?;
        let mut conversations = Vec::new();
        let mut current_peer: Option<String> = None;
        let mut last_record: Option<MessageRecord> = None;
        let mut unread: u32 = 0;

        let flush = |conversations: &mut Vec<ConversationDto>,
                     current_peer: &mut Option<String>,
                     last_record: &mut Option<MessageRecord>,
                     unread: &mut u32|
         -> StorageResult<()> {
            let Some(peer) = current_peer.take() else {
                return Ok(());
            };
            let Some(record) = last_record.take() else {
                return Err(StorageError::Corrupted(
                    "peer index references no message".to_owned(),
                ));
            };
            let last_message_at = datetime_from_ms(record.occurred_at_ms)?;
            conversations.push(ConversationDto {
                peer: Peer::new(peer),
                preview: make_preview(&record.body),
                last_message_at,
                last_message_id: sms_core::MessageId::new(record.public_id),
                unread_count: UnreadCount(*unread),
            });
            *unread = 0;
            Ok(())
        };

        for entry in index.iter()? {
            let (key, _) = entry?;
            let (peer, seq) = decode_peer_key(key.value())?;
            let raw = messages.get(seq)?.ok_or_else(|| {
                StorageError::Corrupted("peer index points to a missing message".to_owned())
            })?;
            let record: MessageRecord = decode_json(raw.value(), "message")?;
            if current_peer.as_deref() != Some(peer.as_str()) {
                flush(
                    &mut conversations,
                    &mut current_peer,
                    &mut last_record,
                    &mut unread,
                )?;
                current_peer = Some(peer);
            }
            if record.direction == sms_core::Direction::In && record.read_at_ms.is_none() {
                unread = unread.saturating_add(1);
            }
            last_record = Some(record);
        }
        flush(
            &mut conversations,
            &mut current_peer,
            &mut last_record,
            &mut unread,
        )?;

        conversations.sort_by(|left, right| {
            right
                .last_message_at
                .cmp(&left.last_message_at)
                .then_with(|| left.peer.as_str().cmp(right.peer.as_str()))
        });

        let total_unread: u64 = conversations
            .iter()
            .map(|conversation| u64::from(conversation.unread_count.get()))
            .sum();
        let total_messages = messages.len()?;
        let stats = SnapshotStats {
            conversations: conversations.len() as u64,
            messages: total_messages,
            unread: total_unread,
        };
        Ok((conversations, stats))
    }

    /// Full storage-owned snapshot portion (conversations/stats/preferences/
    /// pending outbound jobs).
    pub fn snapshot(&self) -> StorageResult<StoreSnapshot> {
        let txn = self.db.begin_read()?;
        let (conversations, stats) = self.aggregate_conversations(&txn)?;
        let preferences = self.preferences_in_txn(&txn)?;
        let pending_job_ids = self.pending_job_ids_in_txn(&txn)?;
        Ok(StoreSnapshot {
            schema_version: SCHEMA_VERSION,
            conversations,
            stats,
            preferences,
            pending_job_ids,
        })
    }

    /// Aggregated conversation summary for one peer, or `None` if it has no
    /// messages.
    pub fn conversation(&self, peer: &Peer) -> StorageResult<Option<ConversationDto>> {
        let txn = self.db.begin_read()?;
        let index = txn.open_table(PEER_INDEX)?;
        let messages = txn.open_table(MESSAGES)?;
        let (lower, upper) = peer_bounds(peer.as_str())?;
        let mut last_record: Option<MessageRecord> = None;
        let mut unread: u32 = 0;
        for entry in index.range(lower.as_slice()..=upper.as_slice())? {
            let (key, _) = entry?;
            let (key_peer, seq) = decode_peer_key(key.value())?;
            if key_peer != peer.as_str() {
                continue;
            }
            let raw = messages.get(seq)?.ok_or_else(|| {
                StorageError::Corrupted("peer index points to a missing message".to_owned())
            })?;
            let record: MessageRecord = decode_json(raw.value(), "message")?;
            if record.direction == sms_core::Direction::In && record.read_at_ms.is_none() {
                unread = unread.saturating_add(1);
            }
            last_record = Some(record);
        }
        let Some(record) = last_record else {
            return Ok(None);
        };
        Ok(Some(ConversationDto {
            peer: peer.clone(),
            preview: make_preview(&record.body),
            last_message_at: datetime_from_ms(record.occurred_at_ms)?,
            last_message_id: sms_core::MessageId::new(record.public_id),
            unread_count: UnreadCount(unread),
        }))
    }

    /// Paginated `messages.list`: returns up to `limit` newest rows with
    /// `seq < before_seq`, in ascending order, with the next older cursor.
    pub fn messages_list(
        &self,
        peer: &Peer,
        before_seq: Option<i64>,
        limit: Option<u32>,
    ) -> StorageResult<MessagesListResult> {
        let limit = match limit {
            None => DEFAULT_MESSAGE_PAGE_LIMIT,
            Some(value) if (1..=MAX_MESSAGE_PAGE_LIMIT).contains(&value) => value,
            Some(_) => {
                return Err(StorageError::InvalidInput(format!(
                    "limit must be in 1..={MAX_MESSAGE_PAGE_LIMIT}"
                )));
            }
        } as usize;
        if before_seq.is_some_and(|value| value <= 0) {
            return Ok(MessagesListResult {
                items: Vec::new(),
                next_before_id: None,
            });
        }
        let txn = self.db.begin_read()?;
        let index = txn.open_table(PEER_INDEX)?;
        let messages = txn.open_table(MESSAGES)?;
        let (lower, upper) = peer_bounds(peer.as_str())?;
        let before_u64 = before_seq.map(|value| value as u64);
        let mut seqs: Vec<u64> = Vec::new();
        for entry in index.range(lower.as_slice()..=upper.as_slice())? {
            let (key, _) = entry?;
            let (key_peer, seq) = decode_peer_key(key.value())?;
            if key_peer != peer.as_str() {
                continue;
            }
            if before_u64.is_none_or(|before| seq < before) {
                seqs.push(seq);
            }
        }
        if seqs.is_empty() {
            return Ok(MessagesListResult {
                items: Vec::new(),
                next_before_id: None,
            });
        }
        let start = seqs.len().saturating_sub(limit);
        let selected = &seqs[start..];
        let next_before_id = if start > 0 {
            selected.first().map(|seq| seq.to_string())
        } else {
            None
        };
        let mut items = Vec::with_capacity(selected.len());
        for &seq in selected {
            let raw = messages.get(seq)?.ok_or_else(|| {
                StorageError::Corrupted("peer index points to a missing message".to_owned())
            })?;
            let record: MessageRecord = decode_json(raw.value(), "message")?;
            let seq_i64 = i64::try_from(seq)
                .map_err(|_| StorageError::Corrupted("message sequence overflow".to_owned()))?;
            items.push(record.to_dto(seq_i64)?);
        }
        Ok(MessagesListResult {
            items,
            next_before_id,
        })
    }

    /// Literal, case-insensitive substring search over peer keys and full
    /// message bodies. Works on Unicode strings directly; wildcard characters
    /// have no special meaning because no query language/SQL is involved.
    pub fn search_conversations(
        &self,
        query: &str,
        limit: Option<u32>,
    ) -> StorageResult<ConversationsSearchResult> {
        let limit = match limit {
            None => MAX_SEARCH_LIMIT,
            Some(value) if (1..=MAX_SEARCH_LIMIT).contains(&value) => value,
            Some(_) => {
                return Err(StorageError::InvalidInput(format!(
                    "limit must be in 1..={MAX_SEARCH_LIMIT}"
                )));
            }
        } as usize;
        let txn = self.db.begin_read()?;
        let (conversations, _) = self.aggregate_conversations(&txn)?;
        let lower_query = query.to_lowercase();
        let mut body_match_peers: HashSet<String> = HashSet::new();
        if !query.is_empty() {
            let messages = txn.open_table(MESSAGES)?;
            for entry in messages.iter()? {
                let (_, raw) = entry?;
                let record: MessageRecord = decode_json(raw.value(), "message")?;
                if record.body.to_lowercase().contains(&lower_query) {
                    body_match_peers.insert(record.peer);
                }
            }
        }
        let peers = conversations
            .into_iter()
            .filter(|conversation| {
                query.is_empty()
                    || conversation
                        .peer
                        .as_str()
                        .to_lowercase()
                        .contains(&lower_query)
                    || body_match_peers.contains(conversation.peer.as_str())
            })
            .take(limit)
            .map(|conversation| conversation.peer)
            .collect();
        Ok(ConversationsSearchResult { peers })
    }

    /// Convenience wrapper accepting the IPC search parameter DTO.
    pub fn search_conversations_params(
        &self,
        params: &ConversationsSearchParams,
    ) -> StorageResult<ConversationsSearchResult> {
        self.search_conversations(&params.query, params.limit)
    }

    fn raw_pref_rows_in_read(
        &self,
        txn: &redb::ReadTransaction,
    ) -> StorageResult<[Option<String>; 4]> {
        let table = txn.open_table(PREFERENCES)?;
        let mut rows: [Option<String>; 4] = std::array::from_fn(|_| None);
        for (index, key) in PREF_KEYS.iter().enumerate() {
            if let Some(guard) = table.get(*key)? {
                rows[index] = Some(guard.value().to_owned());
            }
        }
        Ok(rows)
    }

    fn preferences_in_txn(&self, txn: &redb::ReadTransaction) -> StorageResult<Preferences> {
        let rows = self.raw_pref_rows_in_read(txn)?;
        Ok(preferences_from_raw_rows(&rows))
    }

    /// Current preferences, falling back per field to defaults if a stored value
    /// is missing or malformed.
    pub fn preferences(&self) -> StorageResult<Preferences> {
        let txn = self.db.begin_read()?;
        self.preferences_in_txn(&txn)
    }

    /// Alias kept for callers using the earlier getter naming.
    pub fn get_preferences(&self) -> StorageResult<Preferences> {
        self.preferences()
    }

    /// Resolve an externally exposed message id (for example `msg-...` or a
    /// migrated legacy id) to its internal monotonically increasing row id.
    pub fn seq_for_public_id(&self, public_id: &str) -> StorageResult<Option<u64>> {
        let txn = self.db.begin_read()?;
        let ids = txn.open_table(PUBLIC_IDS)?;
        let found: Option<u64> = ids.get(public_id)?.map(|value| value.value());
        Ok(found)
    }

    /// Validate and apply a whitelisted preference patch atomically.
    pub fn update_preferences(&self, patch: &PreferencesPatch) -> StorageResult<Preferences> {
        validate_preferences_patch(patch)?;
        let _guard = self.lock_writes();
        let now_ms = self.clock.now_unix_ms();
        let txn = self.db.begin_write()?;
        let mut current;
        {
            let mut table = txn.open_table(PREFERENCES)?;
            let mut rows: [Option<String>; 4] = std::array::from_fn(|_| None);
            for (index, key) in PREF_KEYS.iter().enumerate() {
                if let Some(guard) = table.get(*key)? {
                    rows[index] = Some(guard.value().to_owned());
                }
            }
            current = preferences_from_raw_rows(&rows);
            if let Some(background) = &patch.background {
                current.background = background.clone();
                write_pref_row(&mut table, "background", &current.background, now_ms)?;
            }
            if let Some(dim) = patch.dim {
                current.dim = dim;
                write_pref_row(&mut table, "dim", &current.dim, now_ms)?;
            }
            if let Some(close_action) = patch.close_action {
                current.close_action = close_action;
                write_pref_row(&mut table, "closeAction", &current.close_action, now_ms)?;
            }
            if let Some(window) = patch.window {
                current.window = Some(window);
                write_pref_row(&mut table, "window", &current.window, now_ms)?;
            }
        }
        txn.commit()?;
        Ok(current)
    }

    fn pending_job_ids_in_txn(&self, txn: &redb::ReadTransaction) -> StorageResult<Vec<RequestId>> {
        let table = txn.open_table(JOBS)?;
        let mut ids = Vec::new();
        for entry in table.iter()? {
            let (_, raw) = entry?;
            let record: JobRecord = decode_json(raw.value(), "job")?;
            if !record.status.is_conclusive() {
                ids.push(RequestId::new(record.request_id));
            }
        }
        ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        Ok(ids)
    }

    /// Ids of outbound jobs that are not conclusively finished, for snapshot
    /// recovery. Unknown/partial/queued jobs remain visible to the UI.
    pub fn pending_job_ids(&self) -> StorageResult<Vec<RequestId>> {
        let txn = self.db.begin_read()?;
        self.pending_job_ids_in_txn(&txn)
    }

    /// Insert a confirmed draft atomically. A duplicate `request_id` with the
    /// same peer/body returns the existing job (`created=false`); a different
    /// peer/body returns `StorageError::RequestConflict` without modifying data.
    pub fn create_outbound_job(&self, draft: OutboundJobDraft) -> StorageResult<JobCreateOutcome> {
        if draft.request_id.as_str().is_empty() {
            return Err(StorageError::InvalidInput(
                "request id must not be empty".to_owned(),
            ));
        }
        if draft.body.as_str().is_empty() {
            return Err(StorageError::InvalidInput(
                "job body must not be empty".to_owned(),
            ));
        }
        if draft.parts.is_empty() || draft.parts.len() > 64 {
            return Err(StorageError::InvalidInput(
                "job parts must contain 1..=64 entries".to_owned(),
            ));
        }
        if draft.parts.iter().any(|part| part.as_str().is_empty()) {
            return Err(StorageError::InvalidInput(
                "job parts must not be empty".to_owned(),
            ));
        }
        if draft.quote_fingerprint.trim().is_empty() {
            return Err(StorageError::InvalidInput(
                "quote fingerprint must not be empty".to_owned(),
            ));
        }

        let _guard = self.lock_writes();
        let now_ms = self.clock.now_unix_ms();
        let txn = self.db.begin_write()?;
        let outcome;
        {
            let mut jobs = txn.open_table(JOBS)?;
            let mut parts_table = txn.open_table(PARTS)?;
            let existing_raw = jobs
                .get(draft.request_id.as_str())?
                .map(|guard| guard.value().to_owned());
            if let Some(raw) = existing_raw {
                let existing: JobRecord = decode_json(&raw, "job")?;
                if existing.peer != draft.peer.as_str() || existing.body != draft.body.as_str() {
                    return Err(StorageError::RequestConflict);
                }
                let mut parts = Vec::with_capacity(existing.quoted_parts as usize);
                for part_no in 1..=existing.quoted_parts {
                    let key = part_key(&existing.request_id, part_no)?;
                    let part_raw = parts_table
                        .get(key.as_slice())?
                        .ok_or_else(|| StorageError::Corrupted("job part is missing".to_owned()))?;
                    parts.push(decode_json::<PartRecord>(part_raw.value(), "job part")?);
                }
                outcome = JobCreateOutcome {
                    job: existing.into_view(parts),
                    created: false,
                };
            } else {
                let quoted_parts = u32::try_from(draft.parts.len())
                    .map_err(|_| StorageError::InvalidInput("too many parts".to_owned()))?;
                let record = JobRecord {
                    request_id: draft.request_id.as_str().to_owned(),
                    peer: draft.peer.as_str().to_owned(),
                    body: draft.body.as_str().to_owned(),
                    channel: SendChannel::UsbLocal,
                    status: JobStatus::Queued,
                    quoted_parts,
                    notice_version: draft.notice_version,
                    quote_fingerprint: draft.quote_fingerprint.clone(),
                    confirmed_at_ms: draft.confirmed_at_ms,
                    created_at_ms: now_ms,
                    updated_at_ms: now_ms,
                    error_code: None,
                    message_id: None,
                };
                let encoded_job = encode_json(&record)?;
                jobs.insert(record.request_id.as_str(), encoded_job.as_str())?;
                let mut part_records = Vec::with_capacity(draft.parts.len());
                for (index, part) in draft.parts.iter().enumerate() {
                    let part_no = u32::try_from(index + 1).map_err(|_| {
                        StorageError::InvalidInput("part number overflow".to_owned())
                    })?;
                    let part_record = PartRecord {
                        part_no,
                        body: part.as_str().to_owned(),
                        status: PartStatus::Pending,
                        device_msg_ref: None,
                        error_code: None,
                        updated_at_ms: now_ms,
                    };
                    let key = part_key(&record.request_id, part_no)?;
                    let encoded_part = encode_json(&part_record)?;
                    parts_table.insert(key.as_slice(), encoded_part.as_str())?;
                    part_records.push(part_record);
                }
                outcome = JobCreateOutcome {
                    job: record.into_view(part_records),
                    created: true,
                };
            }
        }
        if outcome.created {
            txn.commit()?;
        }
        Ok(outcome)
    }

    /// Fetch an outbound job with its ordered parts.
    pub fn get_job(&self, request_id: &RequestId) -> StorageResult<Option<JobView>> {
        let txn = self.db.begin_read()?;
        let jobs = txn.open_table(JOBS)?;
        let parts_table = txn.open_table(PARTS)?;
        let Some(raw) = jobs
            .get(request_id.as_str())?
            .map(|guard| guard.value().to_owned())
        else {
            return Ok(None);
        };
        let record: JobRecord = decode_json(&raw, "job")?;
        let mut parts = Vec::with_capacity(record.quoted_parts as usize);
        for part_no in 1..=record.quoted_parts {
            let key = part_key(&record.request_id, part_no)?;
            let part_raw = parts_table
                .get(key.as_slice())?
                .ok_or_else(|| StorageError::Corrupted("job part is missing".to_owned()))?;
            parts.push(decode_json::<PartRecord>(part_raw.value(), "job part")?);
        }
        Ok(Some(record.into_view(parts)))
    }

    /// Atomically advance a job (and optionally its single part G1 details).
    /// Allowed edges are one-way; only Unknown may be reconciled. Terminal
    /// Delivered/Failed/PartialFailed states are immutable. Unknown outcomes
    /// must be recorded explicitly and are never auto-retried by this store.
    pub fn transition_outbound_job(&self, update: JobTransition) -> StorageResult<JobView> {
        fn allowed(from: JobStatus, to: JobStatus) -> bool {
            use JobStatus::*;
            from == to
                || matches!(
                    (from, to),
                    (Queued, InFlight | Failed | Unknown)
                        | (
                            InFlight,
                            DeviceAccepted | Submitted | Delivered | Failed | Unknown
                        )
                        | (DeviceAccepted, Submitted | Delivered | Failed | Unknown)
                        | (Submitted, Delivered | Failed | Unknown)
                        | (Unknown, Submitted | Delivered | Failed)
                )
        }
        if let Some(code) = &update.error_code {
            if code.len() > 64
                || !code
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return Err(StorageError::InvalidInput(
                    "job error code is invalid".to_owned(),
                ));
            }
        }
        if let Some(reference) = update.device_msg_ref {
            if !(0..=255).contains(&reference) {
                return Err(StorageError::InvalidInput(
                    "device message reference is invalid".to_owned(),
                ));
            }
        }
        let _guard = self.lock_writes();
        let now_ms = self.clock.now_unix_ms();
        let txn = self.db.begin_write()?;
        let view;
        {
            let mut jobs = txn.open_table(JOBS)?;
            let mut parts_table = txn.open_table(PARTS)?;
            let raw = jobs
                .get(update.request_id.as_str())?
                .map(|value| value.value().to_owned())
                .ok_or_else(|| {
                    StorageError::InvalidInput("outbound job does not exist".to_owned())
                })?;
            let mut record: JobRecord = decode_json(&raw, "job")?;
            if !allowed(record.status, update.next)
                || (!update.expected.contains(&record.status) && record.status != update.next)
            {
                return Err(StorageError::InvalidInput(
                    "outbound job state transition is not allowed".to_owned(),
                ));
            }
            let mut parts = Vec::with_capacity(record.quoted_parts as usize);
            for part_no in 1..=record.quoted_parts {
                let key = part_key(&record.request_id, part_no)?;
                let part_raw = parts_table
                    .get(key.as_slice())?
                    .ok_or_else(|| StorageError::Corrupted("job part is missing".to_owned()))?;
                parts.push(decode_json::<PartRecord>(part_raw.value(), "job part")?);
            }
            if record.status == update.next {
                view = record.into_view(parts);
            } else {
                record.status = update.next;
                record.updated_at_ms = now_ms;
                if let Some(code) = &update.error_code {
                    record.error_code = Some(code.clone());
                }
                if update.part_status.is_some()
                    || update.device_msg_ref.is_some()
                    || update.error_code.is_some()
                {
                    let part = parts
                        .first_mut()
                        .ok_or_else(|| StorageError::Corrupted("job part is missing".to_owned()))?;
                    if let Some(status) = update.part_status {
                        part.status = status;
                    }
                    if let Some(reference) = update.device_msg_ref {
                        part.device_msg_ref = Some(reference);
                    }
                    if let Some(code) = &update.error_code {
                        part.error_code = Some(code.clone());
                    }
                    part.updated_at_ms = now_ms;
                    let key = part_key(&record.request_id, 1)?;
                    let encoded = encode_json(part)?;
                    parts_table.insert(key.as_slice(), encoded.as_str())?;
                }
                let encoded_job = encode_json(&record)?;
                jobs.insert(record.request_id.as_str(), encoded_job.as_str())?;
                view = record.into_view(parts);
            }
        }
        txn.commit()?;
        Ok(view)
    }

    /// Apply a batch of one-way part transitions and the aggregate job state in
    /// one redb transaction. Replaying an already-applied target is idempotent;
    /// terminal parts are immutable and invalid input changes nothing.
    pub fn transition_outbound_parts(&self, update: PartsTransition) -> StorageResult<JobView> {
        fn valid_code(code: &Option<String>) -> bool {
            code.as_ref().is_none_or(|c| {
                c.len() <= 64
                    && c.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            })
        }
        fn part_allowed(from: PartStatus, to: PartStatus) -> bool {
            use PartStatus::*;
            from == to
                || matches!(
                    (from, to),
                    (Pending, SentToDevice | Failed | Unknown)
                        | (
                            SentToDevice,
                            DeviceAccepted | Submitted | Delivered | Failed | Unknown
                        )
                        | (DeviceAccepted, Submitted | Delivered | Failed | Unknown)
                        | (Submitted, Delivered | Failed | Unknown)
                        | (Unknown, Submitted | Delivered | Failed)
                )
        }
        fn job_allowed(from: JobStatus, to: JobStatus) -> bool {
            use JobStatus::*;
            from == to
                || matches!(
                    (from, to),
                    (Queued, InFlight | Failed | Unknown)
                        | (
                            InFlight,
                            DeviceAccepted
                                | Submitted
                                | Delivered
                                | PartialFailed
                                | Failed
                                | Unknown
                        )
                        | (
                            DeviceAccepted,
                            Submitted | Delivered | PartialFailed | Failed | Unknown
                        )
                        | (Submitted, Delivered | PartialFailed | Failed | Unknown)
                        | (Unknown, Submitted | Delivered | PartialFailed | Failed)
                )
        }
        if !valid_code(&update.error_code) || update.parts.is_empty() {
            return Err(StorageError::InvalidInput(
                "invalid parts transition".to_owned(),
            ));
        }
        for part in &update.parts {
            if !valid_code(&part.error_code)
                || part.device_msg_ref.is_some_and(|r| !(0..=255).contains(&r))
            {
                return Err(StorageError::InvalidInput(
                    "invalid part transition field".to_owned(),
                ));
            }
        }
        let _guard = self.lock_writes();
        let now_ms = self.clock.now_unix_ms();
        let txn = self.db.begin_write()?;
        let view;
        {
            let mut jobs = txn.open_table(JOBS)?;
            let mut parts_table = txn.open_table(PARTS)?;
            let raw = jobs
                .get(update.request_id.as_str())?
                .map(|v| v.value().to_owned())
                .ok_or_else(|| {
                    StorageError::InvalidInput("outbound job does not exist".to_owned())
                })?;
            let mut record: JobRecord = decode_json(&raw, "job")?;
            let mut parts = Vec::with_capacity(record.quoted_parts as usize);
            for part_no in 1..=record.quoted_parts {
                let key = part_key(&record.request_id, part_no)?;
                let part_raw = parts_table
                    .get(key.as_slice())?
                    .ok_or_else(|| StorageError::Corrupted("job part is missing".to_owned()))?;
                parts.push(decode_json::<PartRecord>(part_raw.value(), "job part")?);
            }
            let mut changed_parts = Vec::new();
            for change in &update.parts {
                let part = parts
                    .get_mut(change.part_no.checked_sub(1).ok_or_else(|| {
                        StorageError::InvalidInput("invalid part number".to_owned())
                    })? as usize)
                    .ok_or_else(|| StorageError::InvalidInput("invalid part number".to_owned()))?;
                if part.part_no != change.part_no
                    || !part_allowed(part.status, change.next)
                    || (!change.expected.contains(&part.status) && part.status != change.next)
                {
                    return Err(StorageError::InvalidInput(
                        "outbound part transition is not allowed".to_owned(),
                    ));
                }
                if part.status != change.next {
                    part.status = change.next;
                    if let Some(reference) = change.device_msg_ref {
                        part.device_msg_ref = Some(reference);
                    }
                    if let Some(code) = &change.error_code {
                        part.error_code = Some(code.clone());
                    }
                    part.updated_at_ms = now_ms;
                    changed_parts.push(part.clone());
                }
            }
            if !job_allowed(record.status, update.next_job)
                || (!update.expected_job.contains(&record.status)
                    && record.status != update.next_job)
            {
                return Err(StorageError::InvalidInput(
                    "outbound job aggregate transition is not allowed".to_owned(),
                ));
            }
            for part in changed_parts {
                let key = part_key(&record.request_id, part.part_no)?;
                let encoded = encode_json(&part)?;
                parts_table.insert(key.as_slice(), encoded.as_str())?;
            }
            if record.status != update.next_job || update.error_code.is_some() {
                record.status = update.next_job;
                record.updated_at_ms = now_ms;
                if let Some(code) = &update.error_code {
                    record.error_code = Some(code.clone());
                }
                let encoded_job = encode_json(&record)?;
                jobs.insert(record.request_id.as_str(), encoded_job.as_str())?;
            }
            view = record.into_view(parts);
        }
        txn.commit()?;
        Ok(view)
    }

    /// Idempotent inbound write exposed inherently as well as via
    /// [`MessageStore`].
    pub fn apply_inbound(&self, inbound: InboundMessage) -> StorageResult<InboundWrite> {
        if inbound.device_msg_id.is_empty() || inbound.id.as_str().is_empty() {
            return Err(StorageError::InvalidInput(
                "inbound message requires non-empty public id and device id".to_owned(),
            ));
        }
        let record = MessageRecord::from_inbound(&inbound);
        let seen_record = SeenRecord {
            first_seen_at_ms: self.clock.now_unix_ms(),
            origin: if inbound.device_cached {
                SeenRecord::ORIGIN_CACHED.to_owned()
            } else {
                SeenRecord::ORIGIN_LIVE.to_owned()
            },
        };
        let encoded_record = encode_json(&record)?;
        let encoded_seen = encode_json(&seen_record)?;
        let _guard = self.lock_writes();
        let txn = self.db.begin_write()?;
        let written: Option<(u64, u32)>;
        {
            let mut seen = txn.open_table(SEEN)?;
            if seen.get(inbound.device_msg_id.as_str())?.is_some() {
                // Duplicate live/cached replay: immutable no-op.
                return Ok(InboundWrite {
                    inserted: false,
                    message: None,
                    conversation: None,
                });
            }
            let mut messages = txn.open_table(MESSAGES)?;
            let mut public_ids = txn.open_table(PUBLIC_IDS)?;
            let mut device_ids = txn.open_table(DEVICE_IDS)?;
            let mut peer_index = txn.open_table(PEER_INDEX)?;
            let mut meta = txn.open_table(META)?;

            if public_ids.get(inbound.id.as_str())?.is_some() {
                return Err(StorageError::PublicIdConflict);
            }
            if device_ids.get(inbound.device_msg_id.as_str())?.is_some() {
                return Ok(InboundWrite {
                    inserted: false,
                    message: None,
                    conversation: None,
                });
            }
            let next_seq = match meta.get(META_NEXT_MESSAGE_SEQ)? {
                Some(guard) => guard.value().parse::<u64>().map_err(|_| {
                    StorageError::Corrupted("next_message_seq is invalid".to_owned())
                })?,
                None => 1,
            }
            .max(1);
            let next_value = next_seq
                .checked_add(1)
                .ok_or_else(|| StorageError::Corrupted("message sequence exhausted".to_owned()))?;
            let next_text = next_value.to_string();
            meta.insert(META_NEXT_MESSAGE_SEQ, next_text.as_str())?;

            messages.insert(next_seq, encoded_record.as_str())?;
            public_ids.insert(inbound.id.as_str(), next_seq)?;
            device_ids.insert(inbound.device_msg_id.as_str(), next_seq)?;
            let index_key = peer_key(inbound.peer.as_str(), next_seq)?;
            peer_index.insert(index_key.as_slice(), 0u8)?;
            seen.insert(inbound.device_msg_id.as_str(), encoded_seen.as_str())?;

            let (lower, upper) = peer_bounds(inbound.peer.as_str())?;
            let mut unread: u32 = 0;
            for entry in peer_index.range(lower.as_slice()..=upper.as_slice())? {
                let (key, _) = entry?;
                let (key_peer, seq) = decode_peer_key(key.value())?;
                if key_peer != inbound.peer.as_str() {
                    continue;
                }
                let raw = messages.get(seq)?.ok_or_else(|| {
                    StorageError::Corrupted("peer index points to a missing message".to_owned())
                })?;
                let existing: MessageRecord = decode_json(raw.value(), "message")?;
                if existing.direction == sms_core::Direction::In && existing.read_at_ms.is_none() {
                    unread = unread.saturating_add(1);
                }
            }
            written = Some((next_seq, unread));
        }
        let (seq, unread) =
            written.ok_or_else(|| StorageError::Backend("inbound write did not run".to_owned()))?;
        txn.commit()?;
        let seq_i64 = i64::try_from(seq)
            .map_err(|_| StorageError::Corrupted("message sequence overflow".to_owned()))?;
        let message = record.to_domain(seq_i64, Some(inbound.repaired))?;
        let conversation = Conversation {
            peer: inbound.peer,
            preview: make_preview(inbound.body.as_str()),
            last_message_at: inbound.received_at,
            last_message_id: inbound.id,
            unread_count: UnreadCount(unread),
        };
        Ok(InboundWrite {
            inserted: true,
            message: Some(message),
            conversation: Some(conversation),
        })
    }

    /// Mark unread inbound messages read atomically; `through_seq` is inclusive.
    pub fn mark_read(&self, request: MarkReadRequest) -> StorageResult<MarkReadResult> {
        let now_ms = self.clock.now_unix_ms();
        let _guard = self.lock_writes();
        let txn = self.db.begin_write()?;
        let changed_and_remaining: (bool, u32);
        {
            let mut messages = txn.open_table(MESSAGES)?;
            let peer_index = txn.open_table(PEER_INDEX)?;
            let (lower, upper) = peer_bounds(request.peer.as_str())?;
            let mut seqs = Vec::new();
            for entry in peer_index.range(lower.as_slice()..=upper.as_slice())? {
                let (key, _) = entry?;
                let (key_peer, seq) = decode_peer_key(key.value())?;
                if key_peer == request.peer.as_str() {
                    seqs.push(seq);
                }
            }
            let mut updated = 0u32;
            let mut remaining = 0u32;
            for seq in seqs {
                let raw_text = {
                    let raw = messages.get(seq)?.ok_or_else(|| {
                        StorageError::Corrupted("peer index points to a missing message".to_owned())
                    })?;
                    raw.value().to_owned()
                };
                let mut record: MessageRecord = decode_json(&raw_text, "message")?;
                if record.direction != sms_core::Direction::In || record.read_at_ms.is_some() {
                    continue;
                }
                let eligible = request
                    .through_seq
                    .is_none_or(|through| i64::try_from(seq).is_ok_and(|value| value <= through));
                if eligible {
                    record.read_at_ms = Some(now_ms);
                    let encoded = encode_json(&record)?;
                    messages.insert(seq, encoded.as_str())?;
                    updated = updated.saturating_add(1);
                } else {
                    remaining = remaining.saturating_add(1);
                }
            }
            changed_and_remaining = (updated > 0, remaining);
        }
        txn.commit()?;
        Ok(MarkReadResult {
            peer: request.peer,
            unread_count: UnreadCount(changed_and_remaining.1),
            changed: changed_and_remaining.0,
        })
    }
}

impl MessageStore for RedbStore {
    type Error = StorageError;

    fn apply_inbound(&self, inbound: InboundMessage) -> Result<InboundWrite, Self::Error> {
        RedbStore::apply_inbound(self, inbound)
    }

    fn mark_read(&self, request: MarkReadRequest) -> Result<MarkReadResult, Self::Error> {
        RedbStore::mark_read(self, request)
    }
}

fn preferences_from_raw_rows(rows: &[Option<String>; 4]) -> Preferences {
    let values: [Option<serde_json::Value>; 4] = std::array::from_fn(|index| {
        rows[index]
            .as_deref()
            .and_then(|raw| decode_json::<PrefRow>(raw, "preference").ok())
            .map(|row| row.value)
    });
    let mut preferences = Preferences::default();
    if let Some(serde_json::Value::String(background)) = &values[0] {
        if !background.contains('\0') && background.len() <= 4096 {
            preferences.background = background.clone();
        }
    }
    if let Some(value) = &values[1] {
        preferences.dim = serde_json::from_value::<DimLevel>(value.clone()).unwrap_or_default();
    }
    if let Some(value) = &values[2] {
        preferences.close_action =
            serde_json::from_value::<CloseAction>(value.clone()).unwrap_or_default();
    }
    if let Some(value) = &values[3] {
        if !value.is_null() {
            preferences.window = serde_json::from_value::<WindowBounds>(value.clone())
                .ok()
                .filter(window_bounds_valid);
        }
    }
    preferences
}

pub(crate) fn write_pref_row<T: serde::Serialize>(
    table: &mut redb::Table<'_, &str, &str>,
    key: &str,
    value: &T,
    now_ms: i64,
) -> StorageResult<()> {
    let value_json = serde_json::to_value(value)
        .map_err(|error| StorageError::Backend(format!("preference encoding failed: {error}")))?;
    let row = PrefRow {
        value: value_json,
        updated_at_ms: now_ms,
    };
    let encoded = encode_json(&row)?;
    table.insert(key, encoded.as_str())?;
    Ok(())
}

pub(crate) fn window_bounds_valid(window: &WindowBounds) -> bool {
    (900..=4000).contains(&window.w)
        && (520..=3000).contains(&window.h)
        && (-100..=2999).contains(&window.l)
        && (-100..=1999).contains(&window.t)
}

fn validate_preferences_patch(patch: &PreferencesPatch) -> StorageResult<()> {
    if let Some(background) = &patch.background {
        if background.contains('\0') || background.len() > 4096 {
            return Err(StorageError::InvalidInput(
                "background value is invalid or too long".to_owned(),
            ));
        }
    }
    if let Some(window) = &patch.window {
        if !window_bounds_valid(window) {
            return Err(StorageError::InvalidInput(
                "window bounds are outside the allowed range".to_owned(),
            ));
        }
    }
    Ok(())
}
