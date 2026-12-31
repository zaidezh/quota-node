//! Crash-Safe Append-Only WAL (CRC32 + Tail Truncation + `sync_data`) & Transactional Columnar Zstd Archiver
//!
//! Guarantees:
//! - Exclusive single-writer data-directory lock (prevents daemon + `--stdio-peer` WAL corruption).
//! - CRC32-framed WAL (`QWL3`) with explicit monotonic `event_ordinal` preserving exact anchor/debit ordering.
//! - Automatic incomplete-tail truncation on startup before accepting any new writes.
//! - Transactional compaction: atomically writes `.qblk.zst` (`sync_all`), then atomically rewrites `wal.qlog`
//!   removing compacted debits, plus ordinal deduplication on replay -> zero double-counting across restarts.

use crate::codec::{
    compress_columnar_debits, decompress_columnar_debits, read_svarint, read_uvarint,
    write_svarint, write_uvarint, ColumnarDebitRecord, PoolCode, StringInterner,
    MAX_ARCHIVE_BLOCK_RECORDS,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use tokio::sync::Notify;

const WAL_MAGIC: &[u8; 4] = b"QWL3";
const MAX_WAL_RECORD_BYTES: usize = 4 * 1024 * 1024;
const WAL_REC_DEBIT: u8 = 1;
const WAL_REC_ANCHOR: u8 = 2;
const WAL_REC_DICT: u8 = 3;
const WAL_REC_EXACT_ANCHOR: u8 = 4;
const WAL_REC_CURVE: u8 = 5;
const WAL_REC_REMOTE_DEBIT: u8 = 6;
const WAL_REC_RELAY_DEBIT: u8 = 7;
const WAL_REC_RELAY_UPGRADE: u8 = 8;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CurveRecord {
    pub event_ordinal: u64,
    pub origin: String,
    pub model: String,
    pub pool: PoolCode,
    pub stats: crate::fitting::OriginFitStats,
}

// Reflected IEEE 802.3 polynomial, expanded once at compile time.
const CRC32_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < table.len() {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = (crc >> 8) ^ CRC32_TABLE[((crc as u8) ^ b) as usize];
    }
    !crc
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AnchorRecord {
    /// Original (incarnation, sequence) for local broadcasts and remote anchors.
    /// Legacy records without a version have no safe replay identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_version: Option<(u32, u64)>,
    /// Remaining outbound hops after this relay. Zero also covers disabled forwarding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_ttl: Option<u8>,
    /// A losing remote reading advances dedup only, even after an older poll is pruned.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub floor_only: bool,
    /// Reconsider only horizon rejections if an incarnation withdraws the watermark.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deferred: bool,
    pub event_ordinal: u64,
    pub ts_sec: f64,
    pub pool: PoolCode,
    pub rem_pct: f64,
    pub server_rem_int: Option<f64>,
    pub window_5h_pct: Option<f64>,
    pub reset_time: Option<String>,
    pub reset_ts_sec: i64,
    pub credits: Option<f64>,
    pub origin_node: String,
}

#[derive(Clone, Debug)]
pub enum WalEvent {
    Debit(ColumnarDebitRecord),
    Archived(ColumnarDebitRecord),
    Anchor(AnchorRecord),
    Curve(CurveRecord),
}

impl WalEvent {
    pub fn ordinal(&self) -> u64 {
        match self {
            Self::Debit(d) | Self::Archived(d) => d.event_ordinal,
            Self::Anchor(a) => a.event_ordinal,
            Self::Curve(c) => c.event_ordinal,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchiveBlockInfo {
    pub file_name: String,
    pub day_tag: String,
    pub records: usize,
    pub min_ts_ds: i64,
    pub max_ts_ds: i64,
    pub compressed_bytes: u64,
    pub raw_json_est_bytes: u64,
    pub ratio: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct StorageMetrics {
    pub wal_path: String,
    pub wal_size_bytes: u64,
    pub wal_bytes_written_session: u64,
    pub wal_writes_session: u64,
    pub wal_records_buffered: usize,
    pub wal_repaired_tail_bytes: u64,
    pub storage_fatal_error: Option<String>,
    pub last_io_error: Option<String>,
    pub corrupt_archive_files: Vec<String>,
    pub total_debits_in_ram: usize,
    pub total_anchors_in_ram: usize,
    pub archive_blocks: Vec<ArchiveBlockInfo>,
    pub archive_total_compressed_bytes: u64,
    pub archive_total_raw_est_bytes: u64,
    pub boot_started_unix: f64,
}

/// Exclusive single-writer lock handle for a data directory
pub struct DirLock {
    _file: File,
}

impl DirLock {
    pub fn acquire(data_dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(data_dir)?;
        // Keep one stable inode across releases of the advisory lock.
        let mut options = OpenOptions::new();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0);
        }
        let file = options
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(data_dir.join("quota-node.lock"))?;
        file.try_lock().map_err(io::Error::from)?;
        Ok(Self { _file: file })
    }
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, msg.into())
}

fn sync_dir(_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(_path)?.sync_all()?;
    Ok(())
}

// Unique staging files allow concurrent preparations and cleanup on cancellation.
struct StagedFile {
    path: PathBuf,
    tracker: Arc<CompactionTracker>,
}
impl Drop for StagedFile {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_file(&self.path) {
            if e.kind() != ErrorKind::NotFound {
                let error = format!("failed to remove staged file {}: {e}", self.path.display());
                eprintln!("[quota-node] WARNING: {error}");
                self.tracker
                    .cleanup_errors
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(error);
            }
        }
    }
}
impl StagedFile {
    fn write(path: &Path, bytes: &[u8], tracker: &Arc<CompactionTracker>) -> io::Result<Self> {
        let tmp = path.with_extension(format!("{}.tmp", rand::random::<u64>()));
        tracker.check()?;
        let mut file = File::create_new(&tmp)?;
        let staged = Self {
            path: tmp,
            tracker: tracker.clone(),
        };
        let result = tracker
            .check()
            .and_then(|_| file.write_all(bytes))
            .and_then(|_| tracker.check())
            .and_then(|_| file.sync_all());
        drop(file);
        result?;
        Ok(staged)
    }
    fn publish(self, path: &Path) -> io::Result<()> {
        fs::rename(&self.path, path)?;
        sync_dir(path.parent().unwrap())
    }
}

// None is reserved for a plausible incomplete write. A complete checksum
// mismatch is corruption, including at EOF.
fn frame(bytes: &[u8], v2: bool) -> io::Result<Option<(&[u8], usize)>> {
    let (len, crc_pos) = if v2 {
        let mut p = 0;
        let len = read_uvarint(bytes, &mut p).ok_or_else(|| invalid("invalid QWL2 length"))?;
        if p > 1 && bytes[p - 1] == 0 {
            return Err(invalid("noncanonical QWL2 length"));
        }
        (
            usize::try_from(len).map_err(|_| invalid("length overflow"))?,
            p,
        )
    } else {
        let Some(raw) = bytes.get(..4) else {
            return Ok(None);
        };
        let len = u32::from_le_bytes(raw.try_into().unwrap()) as usize;
        let n = (bytes.len() - 4).min(4);
        if bytes[4..4 + n] != crc32_ieee(raw).to_le_bytes()[..n] {
            return Err(invalid("WAL length checksum failure"));
        }
        (len, 8)
    };
    if !(1..=MAX_WAL_RECORD_BYTES).contains(&len) {
        return Err(invalid("invalid WAL frame size"));
    }
    let end = crc_pos + 4 + len;
    let Some(body) = bytes.get(crc_pos + 4..end) else {
        return Ok(None);
    };
    if bytes[crc_pos..crc_pos + 4] != crc32_ieee(body).to_le_bytes() {
        return Err(invalid("WAL body checksum failure"));
    }
    Ok(Some((body, end)))
}

fn checked_frame(bytes: &[u8], v2: bool) -> io::Result<Option<(&[u8], usize)>> {
    let result = frame(bytes, v2)?;
    if result.is_none() && (1..bytes.len()).any(|i| matches!(frame(&bytes[i..], v2), Ok(Some(_)))) {
        return Err(invalid("valid frame after incomplete WAL record"));
    }
    Ok(result)
}

pub struct ReplayResult {
    pub events: Vec<WalEvent>,
}

pub(crate) struct WalBatch {
    _permit: tokio::sync::OwnedMutexGuard<()>,
    path: PathBuf,
    expected: u64,
    bytes: Vec<u8>,
    records: usize,
}

impl WalBatch {
    pub(crate) fn flush(
        self,
        state: &tokio::sync::RwLock<crate::state::NodeState>,
    ) -> io::Result<usize> {
        let result = append_wal(&self.path, self.expected, &self.bytes);
        state
            .blocking_write()
            .store
            .finish_wal(self.bytes.len(), self.records, result)
    }
}

fn append_wal(path: &Path, expected: u64, bytes: &[u8]) -> io::Result<usize> {
    let mut fh = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    let start_len = fh.seek(SeekFrom::End(0))?;
    let need_header = start_len == 0;
    if start_len != expected {
        return Err(invalid("WAL length changed since recovery"));
    }
    if !need_header {
        fh.rewind()?;
        let mut magic = [0; 4];
        fh.read_exact(&mut magic)?;
        if &magic != WAL_MAGIC {
            return Err(invalid("invalid WAL header during append"));
        }
        fh.seek(SeekFrom::End(0))?;
    }
    let mut written = 0usize;
    if let Err(e) = (|| -> std::io::Result<()> {
        if need_header {
            fh.write_all(WAL_MAGIC)?;
            written += WAL_MAGIC.len();
        }
        fh.write_all(bytes)?;
        written += bytes.len();
        let start = std::time::Instant::now();
        let synced = fh.sync_data();
        crate::observe::timing(quota_observe::flight::Metric::WalSync, start);
        synced?;
        if need_header {
            sync_dir(path.parent().unwrap())?;
        }
        Ok(())
    })() {
        // Roll back partial tail so subsequent retries never leave corrupt prefix bytes!
        fh.set_len(start_len)?;
        fh.sync_all()?;
        return Err(e);
    }
    Ok(written)
}

pub struct AppendOnlyStore {
    pub(crate) compactions: Arc<CompactionTracker>,
    wal_path: PathBuf,
    pub(crate) archive_dir: PathBuf,
    #[cfg(test)]
    fault: Option<&'static str>,
    _lock: Option<DirLock>,
    pending_wal_bytes: Vec<u8>,
    pending_records: usize,
    next_ordinal: u64,
    writable: bool,
    curves: Vec<CurveRecord>,
    // A grant can arrive after its debit was archived or staged for archiving.
    debit_relay_upgrades: BTreeMap<u64, u8>,
    pub metrics: StorageMetrics,
}

impl AppendOnlyStore {
    pub fn open(data_dir: &Path, now_unix: f64, require_lock: bool) -> std::io::Result<Self> {
        fs::create_dir_all(data_dir)?;
        let lock = if require_lock {
            Some(DirLock::acquire(data_dir)?)
        } else {
            None
        };
        let archive_dir = data_dir.join("archive");
        fs::create_dir_all(&archive_dir)?;
        let wal_path = data_dir.join("wal.qlog");
        let wal_size = if wal_path.try_exists()? {
            fs::metadata(&wal_path)?.len()
        } else {
            0
        };
        sync_dir(data_dir)?;
        let store = Self {
            compactions: Arc::default(),
            wal_path: wal_path.clone(),
            archive_dir,
            #[cfg(test)]
            fault: None,
            _lock: lock,
            pending_wal_bytes: Vec::with_capacity(1024),
            pending_records: 0,
            next_ordinal: 1,
            curves: Vec::new(),
            debit_relay_upgrades: BTreeMap::new(),
            writable: wal_size == 0 && fs::read_dir(data_dir.join("archive"))?.next().is_none(),
            metrics: StorageMetrics {
                wal_path: wal_path.to_string_lossy().to_string(),
                wal_size_bytes: wal_size,
                boot_started_unix: now_unix,
                ..Default::default()
            },
        };
        Ok(store)
    }

    pub fn fail(&mut self, err: &io::Error) {
        self.writable = false;
        self.metrics.last_io_error = Some(err.to_string());
        self.metrics.storage_fatal_error = Some(err.to_string());
    }
    pub fn writable(&self) -> bool {
        self.writable
    }

    fn replace_wal(&mut self, bytes: &[u8]) -> io::Result<()> {
        Self::validate_replacement(bytes, &self.debit_relay_upgrades)?;
        let staged = StagedFile::write(&self.wal_path, bytes, &self.compactions)?;
        self.publish_wal(staged, bytes.len() as u64)
    }

    fn validate_replacement(bytes: &[u8], upgrades: &BTreeMap<u64, u8>) -> io::Result<()> {
        let mut remaining = bytes
            .strip_prefix(WAL_MAGIC)
            .ok_or_else(|| invalid("invalid replacement WAL magic"))?;
        let mut dict = StringInterner::new();
        let mut ordered = BTreeMap::new();
        while !remaining.is_empty() {
            let (body, used) = checked_frame(remaining, false)?
                .ok_or_else(|| invalid("incomplete replacement WAL"))?;
            if let Some((ord, ttl)) = Self::relay_upgrade(body)? {
                // The target may be in a published archive outside this WAL.
                if upgrades.get(&ord) != Some(&ttl) {
                    return Err(invalid("unexpected replacement relay upgrade"));
                }
            } else if let Some(event) = parse_body(body, None, &mut dict)
                .ok_or_else(|| invalid("invalid replacement WAL body"))?
            {
                insert_event(&mut ordered, event)?;
            }
            remaining = &remaining[used..];
        }
        next_ordinal(&ordered)?;
        Ok(())
    }

    fn publish_wal(&mut self, staged: StagedFile, size: u64) -> io::Result<()> {
        fs::rename(&staged.path, &self.wal_path)?;
        // The destination has changed even if directory durability is uncertain.
        self.metrics.wal_size_bytes = size;
        let result = self
            .check_fault("directory sync")
            .and_then(|_| sync_dir(self.wal_path.parent().unwrap()));
        if let Err(ref e) = result {
            self.fail(e);
        }
        result
    }

    fn check_fault(&self, _phase: &str) -> io::Result<()> {
        #[cfg(test)]
        if self.fault == Some(_phase) {
            return Err(io::Error::other(_phase.to_owned()));
        }
        Ok(())
    }

    pub fn next_incarnation(&self) -> io::Result<u32> {
        let path = self.wal_path.with_file_name("incarnation");
        let last = if path.try_exists()? {
            u32::from_le_bytes(
                fs::read(&path)?
                    .try_into()
                    .map_err(|_| invalid("invalid incarnation"))?,
            )
        } else {
            0
        };
        let next = last
            .checked_add(1)
            .ok_or_else(|| invalid("incarnation exhausted"))?
            .max(self.metrics.boot_started_unix as u32);
        StagedFile::write(&path, &next.to_le_bytes(), &self.compactions)?.publish(&path)?;
        Ok(next)
    }

    pub fn alloc_ordinal(&mut self) -> u64 {
        let o = self.next_ordinal;
        if let Some(next) = o.checked_add(1) {
            self.next_ordinal = next;
        } else {
            self.fail(&invalid("WAL ordinal exhausted"));
        }
        o
    }

    fn encode_dict_body(is_node: bool, id: u16, name: &str) -> Vec<u8> {
        let mut rec = Vec::with_capacity(8 + name.len());
        rec.push(WAL_REC_DICT);
        rec.push(if is_node { 1 } else { 0 });
        write_uvarint(&mut rec, id as u64);
        let b = name.as_bytes();
        write_uvarint(&mut rec, b.len() as u64);
        rec.extend_from_slice(b);
        rec
    }

    fn encode_debit_body(r: &ColumnarDebitRecord) -> Vec<u8> {
        let mut rec = Vec::with_capacity(40);
        rec.push(if r.source_version.is_some() && r.relay_ttl.is_some() {
            WAL_REC_RELAY_DEBIT
        } else if r.source_version.is_some() {
            WAL_REC_REMOTE_DEBIT
        } else {
            WAL_REC_DEBIT
        });
        write_uvarint(&mut rec, r.event_ordinal);
        write_svarint(&mut rec, r.ts_ds);
        write_uvarint(&mut rec, r.origin_id as u64);
        rec.push(r.pool as u8);
        write_uvarint(&mut rec, r.model_id as u64);
        write_uvarint(&mut rec, r.elapsed_ds as u64);
        write_svarint(&mut rec, r.actual_ubp);
        write_svarint(&mut rec, r.pred_ubp);
        write_uvarint(&mut rec, r.prefill_share_permille as u64);
        write_uvarint(&mut rec, r.equiv_out_tokens);
        if let Some((inc, seq)) = r.source_version {
            write_uvarint(&mut rec, inc.into());
            write_uvarint(&mut rec, seq);
            if let Some(ttl) = r.relay_ttl {
                rec.push(ttl);
            }
        }
        rec
    }

    fn encode_anchor_body(a: &AnchorRecord) -> Vec<u8> {
        // Preserve fractional timestamps, display fields and optional values exactly.
        let mut rec = vec![WAL_REC_EXACT_ANCHOR];
        serde_json::to_writer(&mut rec, a).expect("anchor serialization to Vec");
        rec
    }

    fn try_frame_record(buf: &mut Vec<u8>, body: &[u8]) -> io::Result<()> {
        if !(1..=MAX_WAL_RECORD_BYTES).contains(&body.len()) {
            return Err(invalid("invalid WAL frame size"));
        }
        let len = (body.len() as u32).to_le_bytes();
        buf.extend_from_slice(&len);
        buf.extend_from_slice(&crc32_ieee(&len).to_le_bytes());
        let crc = crc32_ieee(body);
        buf.extend_from_slice(&crc.to_le_bytes());
        buf.extend_from_slice(body);
        Ok(())
    }

    pub fn stage_dict_define(&mut self, is_node: bool, id: u16, name: &str) {
        let body = Self::encode_dict_body(is_node, id, name);
        self.push_framed(&body);
    }

    pub fn stage_debit(&mut self, r: &ColumnarDebitRecord) {
        let body = Self::encode_debit_body(r);
        self.push_framed(&body);
    }

    fn relay_upgrade_body(ordinal: u64, ttl: u8) -> Vec<u8> {
        let mut body = vec![WAL_REC_RELAY_UPGRADE, ttl];
        body.extend_from_slice(&ordinal.to_le_bytes());
        body
    }

    fn relay_upgrade(body: &[u8]) -> io::Result<Option<(u64, u8)>> {
        let [WAL_REC_RELAY_UPGRADE, ttl, bytes @ ..] = body else {
            return Ok(None);
        };
        let ord = u64::from_le_bytes(
            bytes
                .try_into()
                .map_err(|_| invalid("invalid relay ordinal"))?,
        );
        if ord == 0 || *ttl == 0 {
            return Err(invalid("invalid relay upgrade"));
        }
        Ok(Some((ord, *ttl)))
    }

    pub fn stage_relay_upgrade(&mut self, ordinal: u64, ttl: u8, debit: bool) {
        self.push_framed(&Self::relay_upgrade_body(ordinal, ttl));
        if debit {
            self.debit_relay_upgrades.insert(ordinal, ttl);
        }
    }

    fn encode_curve_body(curve: &CurveRecord) -> Vec<u8> {
        let mut body = vec![WAL_REC_CURVE];
        serde_json::to_writer(&mut body, curve).expect("curve serialization to Vec");
        body
    }

    pub fn stage_curve(&mut self, curve: CurveRecord) {
        if !curve.stats.valid_kappa() {
            return;
        }
        self.push_framed(&Self::encode_curve_body(&curve));
        if self.writable {
            self.curves.push(curve);
        }
    }

    pub fn stage_anchor(&mut self, a: &AnchorRecord) {
        let body = Self::encode_anchor_body(a);
        self.push_framed(&body);
    }

    fn push_framed(&mut self, body: &[u8]) {
        if !self.writable {
            return;
        }
        if let Err(e) = Self::try_frame_record(&mut self.pending_wal_bytes, body) {
            self.fail(&e);
            return;
        }
        self.pending_records += 1;
        self.metrics.wal_records_buffered = self.pending_records;
    }

    fn pending_prefix(&self) -> io::Result<Option<(usize, usize)>> {
        if !self.writable {
            return Err(invalid(
                self.metrics
                    .storage_fatal_error
                    .as_deref()
                    .unwrap_or("WAL recovery required before append"),
            ));
        }
        if self.pending_wal_bytes.is_empty() {
            return Ok(None);
        }
        Ok(Some((self.pending_wal_bytes.len(), self.pending_records)))
    }

    // Keep the prefix queued until durable. Concurrent admissions only append
    // to the suffix, so neither failure nor cancellation can reorder records.
    pub(crate) fn wal_batch(
        &self,
        permit: tokio::sync::OwnedMutexGuard<()>,
    ) -> io::Result<Option<WalBatch>> {
        Ok(self.pending_prefix()?.map(|(_, records)| WalBatch {
            _permit: permit,
            path: self.wal_path.clone(),
            expected: self.metrics.wal_size_bytes,
            bytes: self.pending_wal_bytes.clone(),
            records,
        }))
    }

    pub fn flush_wal(&mut self) -> io::Result<usize> {
        let Some((len, records)) = self.pending_prefix()? else {
            return Ok(0);
        };
        let res = append_wal(
            &self.wal_path,
            self.metrics.wal_size_bytes,
            &self.pending_wal_bytes,
        );
        self.finish_wal(len, records, res)
    }

    fn finish_wal(
        &mut self,
        len: usize,
        records: usize,
        res: io::Result<usize>,
    ) -> io::Result<usize> {
        match res {
            Ok(written) => {
                self.pending_wal_bytes.drain(..len);
                self.pending_records -= records;
                self.metrics.wal_records_buffered = self.pending_records;
                self.metrics.wal_bytes_written_session += written as u64;
                self.metrics.wal_writes_session += 1;
                self.metrics.wal_size_bytes += written as u64;
                if self.writable {
                    self.metrics.last_io_error = None;
                }
                Ok(written)
            }
            Err(e) => {
                self.fail(&e);
                Err(e)
            }
        }
    }

    pub fn replay_all_ordered(
        &mut self,
        interner: &mut StringInterner,
    ) -> io::Result<ReplayResult> {
        self.writable = false;
        self.metrics.storage_fatal_error = None;
        let mut ordered = BTreeMap::new();
        self.curves.clear();
        self.debit_relay_upgrades.clear();
        self.metrics.archive_blocks.clear();
        self.metrics.archive_total_compressed_bytes = 0;
        self.metrics.archive_total_raw_est_bytes = 0;
        let mut paths = fs::read_dir(&self.archive_dir)?
            .map(|e| e.map(|v| v.path()))
            .collect::<io::Result<Vec<_>>>()?;
        paths.sort();
        for path in paths {
            if path.extension().is_none_or(|ext| ext != "zst") {
                continue;
            }
            let bytes = fs::read(&path)?;
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let records = match decompress_columnar_debits(&bytes) {
                Ok(v) => v,
                Err(err) => {
                    let mut magic = [0];
                    zstd::stream::Decoder::new(&bytes[..])?.read_exact(&mut magic)?;
                    if magic[0] != 0xc2 {
                        return Err(invalid(format!("archive {name}: {err}")));
                    }
                    // v2 snapshots overlapped each other and the unpruned v1 WAL.
                    let backup = path.with_extension("zst.v2.bak");
                    if backup.try_exists()? {
                        return Err(invalid(format!(
                            "legacy archive backup already exists for {name}"
                        )));
                    }
                    fs::rename(&path, &backup)?;
                    sync_dir(&self.archive_dir)?;
                    eprintln!("[quota-node] legacy Columnar v2 snapshot {name} quarantined as {name}.v2.bak; recovering from WAL only");
                    continue;
                }
            };
            let tag = name
                .trim_end_matches(".qblk.zst")
                .rsplit_once('-')
                .map(|(tag, _)| tag)
                .unwrap_or(&name)
                .to_owned();
            self.cache_block(block_info(name, tag, &records, bytes.len())?);
            for d in records {
                insert_event(&mut ordered, WalEvent::Archived(d))?;
            }
        }
        let original = if self.wal_path.try_exists()? {
            fs::read(&self.wal_path)?
        } else {
            Vec::new()
        };
        self.metrics.wal_size_bytes = original.len() as u64;
        let legacy = if original.starts_with(b"QWAL") {
            Some(1)
        } else if original.starts_with(b"QWL2") {
            Some(2)
        } else if original.is_empty() || original.starts_with(WAL_MAGIC) {
            None
        } else {
            return Err(invalid("short or unknown wal.qlog magic"));
        };
        // Older writers pre-interned the local node without emitting its definition.
        let mut dict = StringInterner::new();
        let mut migrated = WAL_MAGIC.to_vec();
        if legacy.is_some() {
            if let Some(local) = interner.node_name(1) {
                dict.intern_node(local)?;
                Self::try_frame_record(&mut migrated, &Self::encode_dict_body(true, 1, local))?;
            }
        }
        let mut converted = Vec::new();
        if legacy == Some(1) {
            if !ordered.is_empty() {
                return Err(invalid("ambiguous legacy WAL with v3 archives"));
            }
            migrate_v1(&original, &mut migrated, &mut dict)?;
            converted = std::mem::take(&mut migrated);
        }
        let buf = if legacy == Some(1) {
            &converted
        } else {
            &original
        };
        let mut pos = 4.min(buf.len());
        // A matching archive entry stays Archived, even after its first WAL overlap.
        let mut seen_wal_ordinals = HashSet::new();
        while pos < buf.len() {
            let Some((body, used)) = checked_frame(&buf[pos..], legacy == Some(2))? else {
                break;
            };
            if legacy == Some(2)
                && matches!(
                    body.first(),
                    Some(&WAL_REC_REMOTE_DEBIT | &WAL_REC_RELAY_DEBIT | &WAL_REC_RELAY_UPGRADE)
                )
            {
                return Err(invalid("invalid QWL2 record type"));
            }
            // Merge metadata into the original event before state replay. It
            // never allocates an ordinal or relaxes duplicate WAL checks.
            if let Some((ord, ttl)) = Self::relay_upgrade(body)? {
                match ordered.get_mut(&ord) {
                    Some(WalEvent::Debit(d) | WalEvent::Archived(d))
                        if d.source_version.is_some() =>
                    {
                        if d.relay_ttl < Some(ttl) {
                            d.relay_ttl = Some(ttl);
                            self.debit_relay_upgrades.insert(ord, ttl);
                        }
                    }
                    Some(WalEvent::Anchor(a)) if a.source_version.is_some() => {
                        a.relay_ttl = a.relay_ttl.max(Some(ttl));
                    }
                    _ => return Err(invalid("missing relay upgrade target")),
                }
            } else if let Some(event) = parse_body(body, None, &mut dict)
                .ok_or_else(|| invalid(format!("invalid WAL record at offset {pos}")))?
            {
                let ord = event.ordinal();
                if !seen_wal_ordinals.insert(ord) {
                    return Err(invalid(format!("duplicate WAL ordinal {ord}")));
                }
                if let WalEvent::Curve(c) = &event {
                    // Never republish an invalid legacy price during compaction.
                    if c.stats.valid_kappa() {
                        self.curves.push(c.clone());
                    }
                }
                insert_event(&mut ordered, event)?;
            }
            if legacy == Some(2) {
                Self::try_frame_record(&mut migrated, body)?;
            }
            pos += used;
        }
        for ev in ordered.values() {
            if let WalEvent::Archived(d) = ev {
                if dict.node_name(d.origin_id).is_none() || dict.model_name(d.model_id).is_none() {
                    return Err(invalid("unresolved archive dictionary reference"));
                }
            }
        }
        self.next_ordinal = next_ordinal(&ordered)?;
        self.metrics.wal_repaired_tail_bytes = (buf.len() - pos) as u64;
        if let Some(v) = legacy {
            let backup = self.wal_path.with_extension(format!("qlog.v{v}.bak"));
            if backup.try_exists()? {
                if fs::read(&backup)? != original {
                    return Err(invalid("conflicting legacy WAL backup"));
                }
            } else {
                StagedFile::write(&backup, &original, &self.compactions)?.publish(&backup)?;
            }
            self.replace_wal(if v == 1 { buf } else { &migrated })?;
        } else if pos < buf.len() {
            let file = OpenOptions::new().write(true).open(&self.wal_path)?;
            self.check_fault("truncate")?;
            file.set_len(pos as u64)?;
            self.metrics.wal_size_bytes = pos as u64;
            self.check_fault("tail sync")?;
            file.sync_all()?;
        }
        *interner = dict;
        self.writable = true;
        Ok(ReplayResult {
            events: ordered.into_values().collect(),
        })
    }

    /// Stream one block at a time so all-time queries never collect the full archive.
    pub fn read_archived_debits_in_range(
        archive_dir: &Path,
        blocks: &[ArchiveBlockInfo],
        ticks: std::ops::RangeInclusive<i64>,
        mut visit: impl FnMut(&ColumnarDebitRecord) -> Result<(), String>,
    ) -> Result<(), String> {
        for block in blocks {
            if block.max_ts_ds < *ticks.start() || block.min_ts_ds > *ticks.end() {
                continue;
            }
            let name = &block.file_name;
            let records = File::open(archive_dir.join(name))
                .and_then(|file| {
                    let mut bytes = Vec::new();
                    file.take(block.compressed_bytes.saturating_add(1))
                        .read_to_end(&mut bytes)?;
                    if bytes.len() as u64 != block.compressed_bytes {
                        return Err(invalid("archive size changed"));
                    }
                    decompress_columnar_debits(&bytes)
                })
                .map_err(|e| format!("history archive {name}: {e}"))?;
            if records.len() != block.records {
                return Err(format!("history archive {name}: record count changed"));
            }
            for d in &records {
                if ticks.contains(&d.ts_ds) {
                    visit(d).map_err(|e| format!("history archive {name}: {e}"))?;
                }
            }
        }
        Ok(())
    }

    fn cache_block(&mut self, info: ArchiveBlockInfo) {
        let m = &mut self.metrics;
        if let Some(index) = m
            .archive_blocks
            .iter()
            .position(|b| b.file_name == info.file_name)
        {
            let old = m.archive_blocks.remove(index);
            m.archive_total_compressed_bytes -= old.compressed_bytes;
            m.archive_total_raw_est_bytes -= old.raw_json_est_bytes;
        }
        m.archive_total_compressed_bytes += info.compressed_bytes;
        m.archive_total_raw_est_bytes += info.raw_json_est_bytes;
        m.archive_blocks.push(info);
    }
}

fn next_ordinal(events: &BTreeMap<u64, WalEvent>) -> io::Result<u64> {
    events
        .keys()
        .next_back()
        .copied()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| invalid("ordinal overflow"))
}

fn insert_event(events: &mut BTreeMap<u64, WalEvent>, event: WalEvent) -> io::Result<()> {
    let ord = event.ordinal();
    if ord == 0 {
        return Err(invalid("zero WAL ordinal"));
    }
    if let Some(existing) = events.get_mut(&ord) {
        match (existing, &event) {
            (WalEvent::Archived(a), WalEvent::Archived(b) | WalEvent::Debit(b)) => {
                // A crash after archive publication can leave an older grant
                // in the WAL. All event data must still match exactly.
                let mut matching = b.clone();
                if a.source_version.is_some() {
                    matching.relay_ttl = a.relay_ttl;
                }
                if *a != matching {
                    return Err(invalid(format!("conflicting event ordinal {ord}")));
                }
                a.relay_ttl = a.relay_ttl.max(b.relay_ttl);
                return Ok(());
            }
            (WalEvent::Debit(_) | WalEvent::Anchor(_) | WalEvent::Curve(_), _) => {
                return Err(invalid(format!("duplicate WAL ordinal {ord}")))
            }
            _ => return Err(invalid(format!("conflicting event ordinal {ord}"))),
        }
    }
    events.insert(ord, event);
    Ok(())
}

fn read_text(buf: &[u8], pos: &mut usize) -> Option<String> {
    let len = usize::try_from(read_uvarint(buf, pos)?).ok()?;
    let end = pos.checked_add(len)?;
    let name = std::str::from_utf8(buf.get(*pos..end)?).ok()?.to_owned();
    *pos = end;
    Some(name)
}

// Legacy bodies lack ordinals and the debit prefill field. No defaults for malformed records.
fn parse_body(
    b: &[u8],
    legacy_ord: Option<u64>,
    dict: &mut StringInterner,
) -> Option<Option<WalEvent>> {
    let mut p = 1;
    let kind = *b.first()?;
    if kind == WAL_REC_DICT {
        let is_node = match b.get(p)? {
            0 => false,
            1 => true,
            _ => return None,
        };
        p += 1;
        let id = read_uvarint(b, &mut p)?.try_into().ok()?;
        let name = read_text(b, &mut p)?;
        if p != b.len() {
            return None;
        }
        dict.register_local_wal_dict(is_node, id, name).ok()?;
        return Some(None);
    }
    if kind == WAL_REC_CURVE && legacy_ord.is_none() {
        let mut curve: CurveRecord = serde_json::from_slice(&b[p..]).ok()?;
        // Normalize before both state replay and the compaction copy.
        curve.stats.normalize_kappa_weight();
        return Some(Some(WalEvent::Curve(curve)));
    }
    if kind == WAL_REC_EXACT_ANCHOR && legacy_ord.is_none() {
        return Some(Some(WalEvent::Anchor(
            serde_json::from_slice(&b[p..]).ok()?,
        )));
    }
    let event_ordinal = match legacy_ord {
        Some(n) => n,
        None => read_uvarint(b, &mut p)?,
    };
    let ts_ds = read_svarint(b, &mut p)?;
    let event = match kind {
        WAL_REC_DEBIT | WAL_REC_REMOTE_DEBIT | WAL_REC_RELAY_DEBIT => {
            let origin_id = read_uvarint(b, &mut p)?.try_into().ok()?;
            let pool = PoolCode::from_u8(*b.get(p)?).ok()?;
            p += 1;
            let model_id = read_uvarint(b, &mut p)?.try_into().ok()?;
            let elapsed_ds = read_uvarint(b, &mut p)?.try_into().ok()?;
            let actual_ubp = read_svarint(b, &mut p)?;
            let pred_ubp = read_svarint(b, &mut p)?;
            let prefill_share_permille = if legacy_ord.is_some() {
                720
            } else {
                u16::try_from(read_uvarint(b, &mut p)?).ok()?
            };
            if prefill_share_permille > 1000 {
                return None;
            }
            let equiv_out_tokens = read_uvarint(b, &mut p)?;
            let source_version = if kind != WAL_REC_DEBIT {
                if legacy_ord.is_some() {
                    return None;
                }
                Some((
                    read_uvarint(b, &mut p)?.try_into().ok()?,
                    read_uvarint(b, &mut p)?,
                ))
            } else {
                None
            };
            if legacy_ord.is_none() {
                dict.node_name(origin_id)?;
                dict.model_name(model_id)?;
            }
            let relay_ttl = if kind == WAL_REC_RELAY_DEBIT {
                let ttl = *b.get(p)?;
                p += 1;
                Some(ttl)
            } else {
                None
            };
            WalEvent::Debit(ColumnarDebitRecord {
                source_version,
                relay_ttl,
                event_ordinal,
                ts_ds,
                origin_id,
                pool,
                model_id,
                elapsed_ds,
                actual_ubp,
                pred_ubp,
                prefill_share_permille,
                equiv_out_tokens,
            })
        }
        WAL_REC_ANCHOR => {
            let pool = PoolCode::from_u8(*b.get(p)?).ok()?;
            p += 1;
            let rem_pct = read_svarint(b, &mut p)? as f64 / 100_000.0;
            let w = read_svarint(b, &mut p)?;
            let reset_ts_sec = read_svarint(b, &mut p)?;
            let credits = read_svarint(b, &mut p)?;
            let origin_node = read_text(b, &mut p)?;
            WalEvent::Anchor(AnchorRecord {
                relay_ttl: None,
                floor_only: false,
                deferred: false,
                source_version: None,
                event_ordinal,
                ts_sec: ts_ds as f64 / 10.0,
                pool,
                rem_pct,
                server_rem_int: Some(rem_pct.round()),
                window_5h_pct: (w >= 0).then_some(w as f64 / 100_000.0),
                reset_time: chrono::DateTime::from_timestamp(reset_ts_sec, 0)
                    .filter(|_| reset_ts_sec > 0)
                    .map(|t| t.to_rfc3339()),
                reset_ts_sec,
                credits: (credits >= 0).then_some(credits as f64 / 100.0),
                origin_node,
            })
        }
        _ => return None,
    };
    (p == b.len()).then_some(Some(event))
}

fn migrate_v1(bytes: &[u8], out: &mut Vec<u8>, dict: &mut StringInterner) -> io::Result<()> {
    let mut nodes: BTreeMap<_, _> = dict
        .all_nodes()
        .into_iter()
        .map(|(id, _)| (id, id))
        .collect();
    let mut models: BTreeMap<_, _> = dict
        .all_models()
        .into_iter()
        .map(|(id, _)| (id, id))
        .collect();
    let mut pos = 4;
    let mut ordinal = 1;
    while pos < bytes.len() {
        let error = || invalid("invalid legacy QWAL record; original left intact");
        let len = usize::try_from(read_uvarint(bytes, &mut pos).ok_or_else(error)?)
            .map_err(|_| error())?;
        if !(1..=MAX_WAL_RECORD_BYTES).contains(&len) {
            return Err(error());
        }
        let end = pos.checked_add(len).ok_or_else(error)?;
        let rec = bytes.get(pos..end).ok_or_else(error)?;
        pos = end;
        let body = if rec[0] == WAL_REC_DICT {
            let mut p = 2;
            let id =
                u16::try_from(read_uvarint(rec, &mut p).ok_or_else(error)?).map_err(|_| error())?;
            let name = read_text(rec, &mut p).ok_or_else(error)?;
            if p != len || id == 0 {
                return Err(error());
            }
            let canonical = match rec[1] {
                0 => {
                    let mid = dict.intern_model(&name)?.0;
                    models.insert(id, mid);
                    mid
                }
                1 => {
                    let oid = dict.intern_node(&name)?.0;
                    nodes.insert(id, oid);
                    oid
                }
                _ => return Err(error()),
            };
            AppendOnlyStore::encode_dict_body(rec[1] == 1, canonical, &name)
        } else {
            let event = parse_body(rec, Some(ordinal), dict).ok_or_else(error)?;
            ordinal = ordinal.checked_add(1).ok_or_else(error)?;
            match event {
                Some(WalEvent::Debit(mut d)) => {
                    d.model_id = *models.get(&d.model_id).ok_or_else(error)?;
                    d.origin_id = *nodes.get(&d.origin_id).ok_or_else(error)?;
                    AppendOnlyStore::encode_debit_body(&d)
                }
                Some(WalEvent::Anchor(a)) => AppendOnlyStore::encode_anchor_body(&a),
                _ => return Err(error()),
            }
        };
        AppendOnlyStore::try_frame_record(out, &body)?;
    }
    Ok(())
}

fn block_info(
    file_name: String,
    day_tag: String,
    records: &[ColumnarDebitRecord],
    len: usize,
) -> io::Result<ArchiveBlockInfo> {
    let raw_json_est_bytes = serde_json::to_vec(records)?.len() as u64;
    Ok(ArchiveBlockInfo {
        file_name,
        day_tag,
        records: records.len(),
        min_ts_ds: records.iter().map(|r| r.ts_ds).min().unwrap_or(i64::MAX),
        max_ts_ds: records.iter().map(|r| r.ts_ds).max().unwrap_or(i64::MIN),
        compressed_bytes: len as u64,
        raw_json_est_bytes,
        ratio: raw_json_est_bytes as f64 / len.max(1) as f64,
    })
}

/// Admission and shutdown are serialized by the NodeState write lock.
/// The guard follows blocking work even when its async caller is dropped.
#[derive(Default)]
pub struct CompactionTracker {
    // Always acquire before the state write lock for WAL append/replacement.
    pub(crate) wal_gate: Arc<tokio::sync::Mutex<()>>,
    cleanup_errors: Mutex<Vec<String>>,
    active: AtomicUsize,
    cancel: AtomicBool,
    idle: Notify,
    #[cfg(test)]
    pub wal_pause: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    #[cfg(test)]
    pub wal_staged: Notify,
    #[cfg(test)]
    pub before_readback: std::sync::OnceLock<(Notify, std::sync::Barrier)>,
}

pub struct CompactionGuard(Arc<CompactionTracker>);

impl CompactionTracker {
    pub fn check_cleanup(&self) -> io::Result<()> {
        let errors = self
            .cleanup_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if errors.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(errors.join("\n")))
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire) != 0
    }

    pub fn start(self: &Arc<Self>) -> CompactionGuard {
        self.active.fetch_add(1, Ordering::AcqRel);
        CompactionGuard(self.clone())
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    fn check(&self) -> io::Result<()> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(io::Error::new(
                ErrorKind::Interrupted,
                "archive staging cancelled",
            ));
        }
        Ok(())
    }

    pub async fn wait_idle(&self) {
        // One shutdown waiter. notify_one retains a permit across the load/await gap.
        while self.active.load(Ordering::Acquire) != 0 {
            self.idle.notified().await;
        }
    }
}

impl Drop for CompactionGuard {
    fn drop(&mut self) {
        if self.0.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.idle.notify_one();
        }
    }
}

impl CompactionGuard {
    pub fn stage_archive_blocks(
        self,
        day_tag: &str,
        records: &[ColumnarDebitRecord],
        dir: &Path,
    ) -> io::Result<(StagedArchive, Self)> {
        let prepared = AppendOnlyStore::prepare_archive_block(day_tag, records, &self.0)?;
        let staged = prepared.stage(dir, &self.0)?;
        // Tuple fields drop in order. Cleanup precedes the idle signal even if
        // the request disappears between staging and acquiring the commit lock.
        Ok((staged, self))
    }
}

pub(crate) struct WalRewrite {
    path: PathBuf,
    tracker: Arc<CompactionTracker>,
    curves: Vec<CurveRecord>,
    debit_relay_upgrades: BTreeMap<u64, u8>,
    pending_bytes: usize,
    next_ordinal: u64,
    pending_records: usize,
}

pub(crate) struct StagedWal {
    dict: StringInterner,
    file: StagedFile,
    size: u64,
    pending_bytes: usize,
    next_ordinal: u64,
    pending_records: usize,
}

impl StagedWal {
    // Called under both the WAL gate and state write lock. After staging
    // an unfiltered snapshot, ordinary new frames have exactly the same
    // meaning as if appended immediately after publication. Relay upgrades
    // can mutate older records, so leave those to the full transaction.
    pub(crate) fn append_admissions(&mut self, store: &AppendOnlyStore) -> io::Result<()> {
        let bytes = store
            .pending_wal_bytes
            .get(self.pending_bytes..)
            .ok_or_else(|| invalid("WAL prefix changed during compaction"))?;
        if bytes.is_empty() || bytes.len() > 1024 * 1024 || !store.writable() {
            return Ok(());
        }
        let mut tail = bytes;
        let mut count = self.pending_records;
        let mut next = self.next_ordinal;
        while !tail.is_empty() {
            let (body, used) =
                checked_frame(tail, false)?.ok_or_else(|| invalid("incomplete WAL suffix"))?;
            if AppendOnlyStore::relay_upgrade(body)?.is_some() {
                return Ok(());
            }
            if let Some(event) = parse_body(body, None, &mut self.dict)
                .ok_or_else(|| invalid("invalid WAL suffix"))?
            {
                let ordinal = event.ordinal();
                if ordinal < next || ordinal >= store.next_ordinal {
                    return Ok(());
                }
                next = ordinal + 1;
            }
            count += 1;
            tail = &tail[used..];
        }
        if count != store.pending_records {
            return Err(invalid("WAL suffix count changed"));
        }
        self.size += append_wal(&self.file.path, self.size, bytes)? as u64;
        self.pending_records = count;
        self.pending_bytes = store.pending_wal_bytes.len();
        self.next_ordinal = store.next_ordinal;
        Ok(())
    }

    pub(crate) fn matches(&self, store: &AppendOnlyStore) -> bool {
        self.pending_records == store.pending_records
    }
}

impl WalRewrite {
    pub(crate) fn stage(
        self,
        interner: &StringInterner,
        anchors: &[AnchorRecord],
        remaining_debits: &[ColumnarDebitRecord],
    ) -> io::Result<StagedWal> {
        let mut new_wal = WAL_MAGIC.to_vec();
        for (id, name) in interner.all_nodes() {
            AppendOnlyStore::try_frame_record(
                &mut new_wal,
                &AppendOnlyStore::encode_dict_body(true, id, &name),
            )?;
        }
        for (id, name) in interner.all_models() {
            AppendOnlyStore::try_frame_record(
                &mut new_wal,
                &AppendOnlyStore::encode_dict_body(false, id, &name),
            )?;
        }
        for c in &self.curves {
            AppendOnlyStore::try_frame_record(
                &mut new_wal,
                &AppendOnlyStore::encode_curve_body(c),
            )?;
        }
        for a in anchors {
            AppendOnlyStore::try_frame_record(
                &mut new_wal,
                &AppendOnlyStore::encode_anchor_body(a),
            )?;
        }
        for r in remaining_debits {
            AppendOnlyStore::try_frame_record(
                &mut new_wal,
                &AppendOnlyStore::encode_debit_body(r),
            )?;
        }
        // Retained anchors already contain their grants. Immutable debit
        // blocks may still need an override, even on anchor-only compaction.
        for (&ord, &ttl) in &self.debit_relay_upgrades {
            AppendOnlyStore::try_frame_record(
                &mut new_wal,
                &AppendOnlyStore::relay_upgrade_body(ord, ttl),
            )?;
        }
        AppendOnlyStore::validate_replacement(&new_wal, &self.debit_relay_upgrades)?;
        let file = StagedFile::write(&self.path, &new_wal, &self.tracker)?;
        #[cfg(test)]
        if let Some(rx) = self.tracker.wal_pause.lock().unwrap().take() {
            self.tracker.wal_staged.notify_one();
            rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        }
        Ok(StagedWal {
            dict: interner.clone(),
            file,
            size: new_wal.len() as u64,
            pending_bytes: self.pending_bytes,
            next_ordinal: self.next_ordinal,
            pending_records: self.pending_records,
        })
    }
}

#[derive(Default)]
pub struct StagedArchive {
    pub max_archived_ord: u64,
    pub first_ord: u64,
    chunks: Vec<(ArchiveBlockInfo, StagedFile)>,
}

impl PreparedArchiveBlock {
    fn stage(self, dir: &Path, tracker: &Arc<CompactionTracker>) -> io::Result<StagedArchive> {
        let mut chunks = Vec::new();
        for (info, bytes, records) in self.chunks {
            let tmp = StagedFile::write(&dir.join(&info.file_name), &bytes, tracker)?;
            #[cfg(test)]
            if let Some((started, release)) = tracker.before_readback.get() {
                started.notify_one();
                release.wait();
            }
            tracker.check()?;
            let bytes = fs::read(&tmp.path)?;
            tracker.check()?;
            if decompress_columnar_debits(&bytes)? != records {
                return Err(invalid("archive read-back mismatch"));
            }
            tracker.check()?;
            chunks.push((info, tmp));
        }
        Ok(StagedArchive {
            chunks,
            first_ord: self.first_ord,
            max_archived_ord: self.max_archived_ord,
        })
    }
}

pub struct PreparedArchiveBlock {
    pub max_archived_ord: u64,
    pub first_ord: u64,
    chunks: Vec<(ArchiveBlockInfo, Vec<u8>, Vec<ColumnarDebitRecord>)>,
}

impl AppendOnlyStore {
    fn prepare_archive_block(
        day_tag: &str,
        records: &[ColumnarDebitRecord],
        tracker: &CompactionTracker,
    ) -> io::Result<PreparedArchiveBlock> {
        tracker.check()?;
        if records.is_empty()
            || records
                .windows(2)
                .any(|w| w[0].event_ordinal >= w[1].event_ordinal)
        {
            return Err(invalid("expected ordered archive input"));
        }
        let mut chunks = Vec::new();
        for chunk in records.chunks(MAX_ARCHIVE_BLOCK_RECORDS) {
            tracker.check()?;
            let compressed = compress_columnar_debits(chunk, 15)?;
            tracker.check()?;
            let name = format!("{day_tag}-{}.qblk.zst", chunk.last().unwrap().event_ordinal);
            chunks.push((
                block_info(name, day_tag.to_owned(), chunk, compressed.len())?,
                compressed,
                chunk.to_vec(),
            ));
        }
        Ok(PreparedArchiveBlock {
            first_ord: records[0].event_ordinal,
            max_archived_ord: records.last().unwrap().event_ordinal,
            chunks,
        })
    }

    // The WAL gate stays held from capture to publication. Admissions only
    // append frames during that interval. Publication requires matching all
    // admissions, including dictionary, curve and relay-only updates.
    pub(crate) fn wal_rewrite(&self) -> WalRewrite {
        WalRewrite {
            path: self.wal_path.clone(),
            tracker: self.compactions.clone(),
            curves: self.curves.clone(),
            debit_relay_upgrades: self.debit_relay_upgrades.clone(),
            pending_bytes: self.pending_wal_bytes.len(),
            next_ordinal: self.next_ordinal,
            pending_records: self.pending_records,
        }
    }

    #[cfg(test)]
    pub fn compact_anchors_only(
        &mut self,
        interner: &StringInterner,
        anchors: &[AnchorRecord],
    ) -> io::Result<()> {
        let empty = StagedArchive {
            first_ord: 0,
            max_archived_ord: 0,
            chunks: vec![],
        };
        self.commit_prepared_block(empty, interner, anchors, &[])
            .map(|_| ())
    }

    pub fn commit_prepared_block(
        &mut self,
        prepared: StagedArchive,
        interner: &StringInterner,
        anchors: &[AnchorRecord],
        remaining_debits: &[ColumnarDebitRecord],
    ) -> io::Result<Vec<ArchiveBlockInfo>> {
        self.flush_wal()?;
        let wal = self
            .wal_rewrite()
            .stage(interner, anchors, remaining_debits)?;
        self.publish_compaction(prepared, wal)
    }

    pub(crate) fn publish_compaction(
        &mut self,
        prepared: StagedArchive,
        wal: StagedWal,
    ) -> io::Result<Vec<ArchiveBlockInfo>> {
        if !wal.matches(self) {
            return Err(invalid("stale WAL replacement"));
        }
        self.flush_wal()?;
        let mut infos = Vec::new();
        for (info, staged) in prepared.chunks {
            staged.publish(&self.archive_dir.join(&info.file_name))?;
            self.cache_block(info.clone());
            infos.push(info);
        }
        self.publish_wal(wal.file, wal.size)?;
        Ok(infos)
    }

    #[cfg(test)]
    pub fn compact_debits_transactionally(
        &mut self,
        day_tag: &str,
        records: &[ColumnarDebitRecord],
        interner: &StringInterner,
        anchors: &[AnchorRecord],
    ) -> std::io::Result<Vec<ArchiveBlockInfo>> {
        let prepared = Self::prepare_archive_block(day_tag, records, &self.compactions)?
            .stage(&self.archive_dir, &self.compactions)?;
        self.commit_prepared_block(prepared, interner, anchors, &[])
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn crc32_ieee_known_vectors() {
        assert_eq!(super::crc32_ieee(b""), 0);
        assert_eq!(super::crc32_ieee(b"123456789"), 0xcbf4_3926);
        assert_eq!(
            super::crc32_ieee(b"The quick brown fox jumps over the lazy dog"),
            0x414f_a339
        );
    }

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut r = [0u8; 4];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut r);
        let p = std::env::temp_dir().join(format!(
            "qnode_{tag}_{:02x}{:02x}{:02x}{:02x}",
            r[0], r[1], r[2], r[3]
        ));
        let _ = fs::create_dir_all(&p);
        p
    }

    #[test]
    fn partial_header_is_truncated_and_new_appends_recover() {
        let dir = temp_dir("wal_crc");
        let mut interner = StringInterner::new();
        let (oid, _) = interner.intern_node("NODE-1").unwrap();
        {
            let mut store = AppendOnlyStore::open(&dir, 1000.0, true).unwrap();
            store.stage_dict_define(true, oid, "NODE-1");
            let o1 = store.alloc_ordinal();
            store.stage_debit(&ColumnarDebitRecord {
                relay_ttl: None,
                source_version: None,
                event_ordinal: o1,
                ts_ds: 17977910000,
                origin_id: oid,
                pool: PoolCode::Codex,
                model_id: 1,
                elapsed_ds: 120,
                actual_ubp: 500,
                pred_ubp: 490,
                prefill_share_permille: 720,
                equiv_out_tokens: 4000,
            });
            store.flush_wal().unwrap();
            // Simulate crash leaving partial corrupt bytes at tail
            let mut fh = OpenOptions::new()
                .append(true)
                .open(dir.join("wal.qlog"))
                .unwrap();
            let mut frame = Vec::new();
            AppendOnlyStore::try_frame_record(&mut frame, &[1; 20]).unwrap();
            fh.write_all(&frame[..6]).unwrap();
        }

        // Reopen: must recover valid record, truncate the 6 corrupt tail bytes, and allow clean new appends!
        {
            let mut store = AppendOnlyStore::open(&dir, 1001.0, true).unwrap();
            let mut int2 = StringInterner::new();
            let evs = store.replay_all_ordered(&mut int2).unwrap().events;
            assert_eq!(evs.len(), 1);
            assert_eq!(store.metrics.wal_repaired_tail_bytes, 6);

            let o2 = store.alloc_ordinal();
            assert_eq!(o2, 2);
            store.stage_debit(&ColumnarDebitRecord {
                relay_ttl: None,
                source_version: None,
                event_ordinal: o2,
                ts_ds: 17977910200,
                origin_id: oid,
                pool: PoolCode::Codex,
                model_id: 1,
                elapsed_ds: 140,
                actual_ubp: 610,
                pred_ubp: 600,
                prefill_share_permille: 710,
                equiv_out_tokens: 5100,
            });
            store.flush_wal().unwrap();
        }

        // Third boot: BOTH records must replay cleanly!
        let mut store3 = AppendOnlyStore::open(&dir, 1002.0, true).unwrap();
        let mut int3 = StringInterner::new();
        let evs3 = store3.replay_all_ordered(&mut int3).unwrap().events;
        assert_eq!(evs3.len(), 2);
        drop(store3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_compaction_and_restart_zero_duplication_and_exact_same_ts_order() {
        let dir = temp_dir("compact_dedup");
        let mut interner = StringInterner::new();
        let (oid, _) = interner.intern_node("NODE-A").unwrap();

        let mut debits = Vec::new();
        let mut anchors = Vec::new();
        {
            let mut store = AppendOnlyStore::open(&dir, 1000.0, true).unwrap();
            // Same decisecond timestamp: Anchor(80%) -> Debit(-0.02%) -> Anchor(79%) -> Debit(-0.03%)
            let o1 = store.alloc_ordinal();
            let a1 = AnchorRecord {
                relay_ttl: None,
                floor_only: false,
                deferred: false,
                source_version: None,
                event_ordinal: o1,
                ts_sec: 1797791000.0,
                pool: PoolCode::Codex,
                rem_pct: 80.0,
                server_rem_int: Some(80.0),
                window_5h_pct: None,
                reset_time: None,
                reset_ts_sec: 0,
                credits: None,
                origin_node: "NODE-A".to_string(),
            };
            store.stage_anchor(&a1);
            anchors.push(a1);

            let o2 = store.alloc_ordinal();
            let d1 = ColumnarDebitRecord {
                relay_ttl: None,
                source_version: None,
                event_ordinal: o2,
                ts_ds: 17977910000,
                origin_id: oid,
                pool: PoolCode::Codex,
                model_id: 1,
                elapsed_ds: 120,
                actual_ubp: 2000, // 0.02%
                pred_ubp: 2000,
                prefill_share_permille: 720,
                equiv_out_tokens: 1000,
            };
            store.stage_debit(&d1);
            debits.push(d1);

            let o3 = store.alloc_ordinal();
            let a2 = AnchorRecord {
                relay_ttl: None,
                floor_only: false,
                deferred: false,
                source_version: Some((u32::MAX, u64::MAX)),
                event_ordinal: o3,
                ts_sec: 1797791000.0,
                pool: PoolCode::Codex,
                rem_pct: 79.0,
                server_rem_int: Some(79.0),
                window_5h_pct: None,
                reset_time: None,
                reset_ts_sec: 0,
                credits: None,
                origin_node: "NODE-A".to_string(),
            };
            store.stage_anchor(&a2);
            anchors.push(a2);

            let o4 = store.alloc_ordinal();
            let d2 = ColumnarDebitRecord {
                relay_ttl: None,
                source_version: None,
                event_ordinal: o4,
                ts_ds: 17977910000,
                origin_id: oid,
                pool: PoolCode::Codex,
                model_id: 1,
                elapsed_ds: 150,
                actual_ubp: 3000, // 0.03%
                pred_ubp: 3000,
                prefill_share_permille: 720,
                equiv_out_tokens: 1500,
            };
            store.stage_debit(&d2);
            debits.push(d2);

            store.flush_wal().unwrap();
            // Compact twice to verify zero duplication!
            store
                .compact_debits_transactionally("2026-12-20", &debits, &interner, &anchors)
                .unwrap();
            store
                .compact_debits_transactionally("2026-12-20", &debits, &interner, &anchors)
                .unwrap();
        }

        // The WAL preserves ordinal order even when the balance is independent of it.
        let mut store2 = AppendOnlyStore::open(&dir, 1005.0, true).unwrap();
        let mut int2 = StringInterner::new();
        let evs = store2.replay_all_ordered(&mut int2).unwrap().events;
        assert_eq!(
            evs.len(),
            4,
            "Compaction + restart must never duplicate debits"
        );
        let ords: Vec<u64> = evs.iter().map(|e| e.ordinal()).collect();
        assert_eq!(
            ords,
            vec![1, 2, 3, 4],
            "Exact interleaved ordinal order must be preserved"
        );
        let restored: Vec<_> = evs
            .into_iter()
            .filter_map(|event| match event {
                WalEvent::Anchor(a) => Some(a),
                _ => None,
            })
            .collect();
        assert_eq!(restored, anchors);
        drop(store2);
        let store = AppendOnlyStore::open(&dir, 1005.0, true).unwrap();
        let mut state =
            crate::state::NodeState::new(crate::config::NodeConfig::default(), store, 1005.0);
        state.recover().unwrap();
        assert_eq!(state.pools[0].rem_pct, Some(78.95));
        drop(state);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_wal_migrates_in_order_and_snapshots_are_quarantined() {
        let dir = crate::regression::TestDir::new();
        let path = dir.0.join("wal.qlog");
        let mut bytes = b"QWAL".to_vec();
        let mut anchor = vec![WAL_REC_ANCHOR];
        write_svarint(&mut anchor, 1000);
        anchor.push(0);
        for v in [8_000_000, -1, 0, -1] {
            write_svarint(&mut anchor, v);
        }
        anchor.extend_from_slice(&[1, b'x']);
        let debit = vec![WAL_REC_DEBIT, 20, 1, 0, 9, 20, 40, 30, 100];
        for rec in [
            AppendOnlyStore::encode_dict_body(false, 9, "legacy"),
            anchor,
            debit,
        ] {
            write_uvarint(&mut bytes, rec.len() as u64);
            bytes.extend(rec);
        }
        fs::write(&path, &bytes).unwrap();
        let archive = dir.0.join("archive");
        fs::create_dir(&archive).unwrap();
        let snapshot = zstd::encode_all(&[0xc2, 0, 0][..], 1).unwrap();
        fs::write(archive.join("old.qblk.zst"), &snapshot).unwrap();
        for _ in 0..2 {
            let st = dir.boot();
            assert_eq!(st.debits.len(), 1);
            assert_eq!(st.persisted_anchors[0].event_ordinal, 1);
            assert_eq!(st.uncompacted_debits[0].event_ordinal, 2);
            assert_eq!(st.debits[0].model, "legacy");
            assert_eq!(st.uncompacted_debits[0].prefill_share_permille, 720);
        }
        assert!(fs::read(path).unwrap().starts_with(WAL_MAGIC));
        assert_eq!(fs::read(dir.0.join("wal.qlog.v1.bak")).unwrap(), bytes);
        assert_eq!(
            fs::read(archive.join("old.qblk.zst.v2.bak")).unwrap(),
            snapshot
        );
    }

    #[test]
    fn corrupt_legacy_unknown_or_short_headers_block_recovery_and_append() {
        let dir = crate::regression::TestDir::new();
        let path = dir.0.join("wal.qlog");
        for bytes in [&b"Q"[..], b"QWL", b"BAD!", b"QWAL\xff"] {
            fs::write(&path, bytes).unwrap();
            let mut store = AppendOnlyStore::open(&dir.0, 0.0, true).unwrap();
            assert!(store
                .replay_all_ordered(&mut StringInterner::new())
                .is_err());
            store.stage_dict_define(true, 1, "local");
            assert!(store.flush_wal().is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn data_directory_is_exclusive_and_reusable_after_close() {
        let dir = crate::regression::TestDir::new();
        let first = DirLock::acquire(&dir.0).unwrap();
        assert!(DirLock::acquire(&dir.0).is_err());
        drop(first);
        assert!(DirLock::acquire(&dir.0).is_ok());
    }

    fn debit(event_ordinal: u64) -> ColumnarDebitRecord {
        ColumnarDebitRecord {
            relay_ttl: None,
            source_version: None,
            event_ordinal,
            ts_ds: 1000,
            origin_id: 1,
            pool: PoolCode::Codex,
            model_id: 1,
            elapsed_ds: 15,
            actual_ubp: 2000,
            pred_ubp: 1000,
            prefill_share_permille: 500,
            equiv_out_tokens: 100,
        }
    }

    #[test]
    fn failed_readback_keeps_wal_and_cleans_temporary_block() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        st.store.stage_debit(&debit(1));
        st.store.flush_wal().unwrap();
        let before = fs::read(&st.store.wal_path).unwrap();
        let tracker = st.compactions.clone();
        let mut prepared =
            AppendOnlyStore::prepare_archive_block("bad", &[debit(1)], &tracker).unwrap();
        // Valid Zstd, wrong contents: checking decompression alone is insufficient.
        prepared.chunks[0].1 = compress_columnar_debits(&[debit(2)], 1).unwrap();
        assert!(prepared.stage(&st.store.archive_dir, &tracker).is_err());
        assert_eq!(fs::read(&st.store.wal_path).unwrap(), before);
        assert_eq!(fs::read_dir(&st.store.archive_dir).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn shutdown_reports_failed_staged_cleanup_after_flushing_wal() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.record_local_debit(1000.0, PoolCode::Codex, "gpt-5", 100, 10.0, 700);
        let path = dir.0.join("stuck.tmp");
        let staged = || StagedFile {
            path: path.clone(),
            tracker: st.compactions.clone(),
        };
        drop(staged());
        st.compactions.check_cleanup().unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("entry"), b"data").unwrap();
        drop(staged());
        let state = tokio::sync::RwLock::new(st);
        let err = crate::shutdown_and_flush(
            &state,
            tokio::sync::watch::channel(false).0,
            tokio::task::JoinSet::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("failed to remove staged file"));
        assert!(err.to_string().contains("stuck.tmp"));
        drop(state);
        assert_eq!(dir.boot().debits.len(), 1);
    }

    #[test]
    fn multi_chunk_limit_readback_and_newer_wal_suffix() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let records: Vec<_> = (1..=MAX_ARCHIVE_BLOCK_RECORDS as u64 + 1)
            .map(debit)
            .collect();
        assert!(compress_columnar_debits(&records, 1).is_err());
        let tracker = st.compactions.clone();
        let prepared = AppendOnlyStore::prepare_archive_block("batch", &records, &tracker).unwrap();
        let newer = debit(records.len() as u64 + 1);
        for d in records.iter().chain([&newer]) {
            st.store.stage_debit(d);
        }
        let infos = st
            .store
            .commit_prepared_block(
                prepared.stage(&st.store.archive_dir, &tracker).unwrap(),
                &st.interner,
                &[],
                std::slice::from_ref(&newer),
            )
            .unwrap();
        assert_eq!(
            infos.iter().map(|x| x.records).collect::<Vec<_>>(),
            [MAX_ARCHIVE_BLOCK_RECORDS, 1]
        );
        drop(st);
        let mut store = AppendOnlyStore::open(&dir.0, 0.0, true).unwrap();
        let replay = store
            .replay_all_ordered(&mut StringInterner::new())
            .unwrap();
        assert_eq!(replay.events.len(), records.len() + 1);
        for (event, expected) in replay.events.iter().zip(records.iter()) {
            assert!(matches!(event,WalEvent::Archived(actual) if actual==expected));
        }
        assert!(matches!(replay.events.last(),Some(WalEvent::Debit(d)) if d==&newer));
    }

    use crate::regression::TestDir;

    fn wal(version: u8, records: Vec<Vec<u8>>) -> Vec<u8> {
        let mut bytes = match version {
            1 => b"QWAL",
            2 => b"QWL2",
            _ => WAL_MAGIC,
        }
        .to_vec();
        for rec in records {
            if version == 3 {
                AppendOnlyStore::try_frame_record(&mut bytes, &rec).unwrap();
            } else {
                write_uvarint(&mut bytes, rec.len() as u64);
                if version == 2 {
                    bytes.extend(crc32_ieee(&rec).to_le_bytes());
                }
                bytes.extend(rec);
            }
        }
        bytes
    }

    fn rejected(bytes: Vec<u8>) -> String {
        let dir = TestDir::new();
        let path = dir.0.join("wal.qlog");
        fs::write(&path, &bytes).unwrap();
        let mut store = AppendOnlyStore::open(&dir.0, 0.0, true).unwrap();
        let e = store
            .replay_all_ordered(&mut StringInterner::new())
            .err()
            .unwrap();
        assert_eq!(e.kind(), ErrorKind::InvalidData);
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert!(!dir.0.join("wal.qlog.v1.bak").exists());
        assert!(!dir.0.join("wal.qlog.v2.bak").exists());
        assert!(store.flush_wal().is_err());
        e.to_string()
    }

    #[test]
    fn first_and_middle_length_flips_and_complete_bad_checksums_preserve_wal() {
        let rec = AppendOnlyStore::encode_dict_body(true, 1, "local");
        for v in [2, 3] {
            let clean = wal(v, vec![rec.clone(); 3]);
            let size = (clean.len() - 4) / 3;
            for start in [4, 4 + size] {
                let mut damaged = clean.clone();
                damaged[start] ^= 64;
                rejected(damaged);
            }
            let mut damaged = clean;
            *damaged.last_mut().unwrap() ^= 1;
            rejected(damaged);
        }
        for bad in [vec![0xff; 10], vec![0x80], vec![0x81, 0x80, 0x80, 0x02]] {
            rejected([b"QWL2".as_slice(), &bad].concat());
        }
        let len = (MAX_WAL_RECORD_BYTES as u32 + 1).to_le_bytes();
        rejected([WAL_MAGIC.as_slice(), &len, &crc32_ieee(&len).to_le_bytes()].concat());
    }

    #[test]
    fn incomplete_tail_is_repaired_only_if_truncate_and_sync_succeed() {
        let rec = AppendOnlyStore::encode_dict_body(true, 1, "local");
        let good = wal(3, vec![rec.clone()]);
        let mut bytes = wal(3, vec![rec.clone(), rec]);
        bytes.pop();
        for fault in [Some("truncate"), Some("tail sync"), None] {
            let dir = TestDir::new();
            let path = dir.0.join("wal.qlog");
            fs::write(&path, &bytes).unwrap();
            let mut st = AppendOnlyStore::open(&dir.0, 0.0, true).unwrap();
            st.fault = fault;
            let result = st.replay_all_ordered(&mut StringInterner::new());
            assert_eq!(result.is_err(), fault.is_some());
            assert_eq!(st.flush_wal().is_err(), fault.is_some());
            if fault.is_none() {
                assert_eq!(fs::read(&path).unwrap(), good);
            }
        }
    }

    #[tokio::test]
    async fn detached_flush_preserves_concurrent_suffix_and_recovery_order() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.record_local_debit(1001., PoolCode::Codex, "fixture", 100, 2., 700);
        let gate = st.compactions.wal_gate.clone();
        let batch = st
            .store
            .wal_batch(gate.clone().lock_owned().await)
            .unwrap()
            .unwrap();
        let state = Arc::new(tokio::sync::RwLock::new(st));
        let mut g = state.write().await;
        g.record_local_debit(1002., PoolCode::Codex, "fixture", 101, 2., 701);
        let worker = state.clone();
        let task = tokio::task::spawn_blocking(move || batch.flush(&worker));
        // A compactor cannot replace the log before publication.
        assert!(gate.try_lock().is_err());
        drop(g);
        task.await.unwrap().unwrap();
        let mut g = state.write().await;
        assert_eq!(g.store.metrics.wal_records_buffered, 1);
        assert!(g.store.flush_wal().unwrap() > 0);
        let expected: Vec<_> = g
            .uncompacted_debits
            .iter()
            .map(|d| d.event_ordinal)
            .collect();
        drop(g);
        drop(state);
        let cold = dir.boot();
        assert_eq!(cold.debits.len(), 2);
        assert_eq!(
            cold.uncompacted_debits
                .iter()
                .map(|d| d.event_ordinal)
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[tokio::test]
    async fn detached_flush_failure_freezes_both_prefix_and_suffix() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.record_local_debit(1001., PoolCode::Codex, "fixture", 100, 2., 700);
        let gate = st.compactions.wal_gate.clone();
        let mut batch = st
            .store
            .wal_batch(gate.clone().lock_owned().await)
            .unwrap()
            .unwrap();
        // The first debit can include dictionary frames.
        let expected_records = batch.records + 1;
        batch.expected += 1;
        st.record_local_debit(1002., PoolCode::Codex, "fixture", 101, 2., 701);
        let queued = st.store.pending_wal_bytes.clone();
        let state = Arc::new(tokio::sync::RwLock::new(st));
        let worker = state.clone();
        assert!(tokio::task::spawn_blocking(move || batch.flush(&worker))
            .await
            .unwrap()
            .is_err());
        let _permit = gate.try_lock().unwrap();
        let mut g = state.write().await;
        assert_eq!(g.store.pending_wal_bytes, queued);
        assert_eq!(g.store.metrics.wal_records_buffered, expected_records);
        assert!(!g.store.writable());
        assert!(g.store.flush_wal().is_err());
    }

    #[test]
    fn flush_wal_syncs_only_pending_data() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.record_local_debit(1001., PoolCode::Codex, "fixture", 100, 2., 700);
        assert!(st.store.flush_wal().unwrap() > 0);
        assert_eq!(st.store.flush_wal().unwrap(), 0);
        drop(st);
        assert_eq!(dir.boot().debits.len(), 1);
    }
    #[test]
    fn post_rename_sync_failure_freezes_ingestion_and_tracks_new_length() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.record_local_debit(1001.0, PoolCode::Codex, "gpt-5", 100, 2.0, 700);
        st.store.flush_wal().unwrap();
        let old = st.store.metrics.wal_size_bytes;
        st.store.fault = Some("directory sync");
        assert!(st
            .store
            .compact_debits_transactionally("block", &st.uncompacted_debits, &st.interner, &[])
            .is_err());
        let len = fs::metadata(&st.store.wal_path).unwrap().len();
        assert_ne!(old, len);
        assert_eq!(len, st.store.metrics.wal_size_bytes);
        assert!(st.store.metrics.storage_fatal_error.is_some());
        st.record_local_debit(1002.0, PoolCode::Codex, "other", 100, 2.0, 700);
        assert_eq!(st.debits.len(), 1);
        assert_eq!(st.outbound_queue.len(), 1);
        assert!(st.store.flush_wal().is_err());
        drop(st);
        assert_eq!(dir.boot().debits.len(), 1);
    }

    #[test]
    fn ordered_legacy_redefinitions_bind_only_subsequent_debits() {
        for node in [true, false] {
            let dir = TestDir::new();
            let d = vec![WAL_REC_DEBIT, 20, 9, 0, 9, 20, 40, 30, 100];
            let define = AppendOnlyStore::encode_dict_body;
            let bytes = wal(
                1,
                vec![
                    define(!node, 9, "fixed"),
                    define(node, 9, "a"),
                    d.clone(),
                    define(node, 9, "b"),
                    d,
                ],
            );
            fs::write(dir.0.join("wal.qlog"), bytes).unwrap();
            for _ in 0..2 {
                let st = dir.boot();
                let names: Vec<_> = st
                    .debits
                    .iter()
                    .map(|d| if node { &d.origin_node } else { &d.model })
                    .collect();
                assert_eq!(names, ["a", "b"]);
            }
        }
    }

    #[test]
    fn unresolved_references_and_modern_redefinitions_never_publish() {
        let define = AppendOnlyStore::encode_dict_body;
        for node in [true, false] {
            rejected(wal(
                1,
                vec![
                    define(!node, 9, "fixed"),
                    vec![1, 20, 9, 0, 9, 20, 40, 30, 100],
                    define(node, 9, "late"),
                ],
            ));
            for v in [2, 3] {
                rejected(wal(v, vec![define(node, 9, "a"), define(node, 9, "b")]));
                let mut d = debit(1);
                d.model_id = 9;
                d.origin_id = 9;
                rejected(wal(
                    v,
                    vec![
                        define(!node, 9, "fixed"),
                        AppendOnlyStore::encode_debit_body(&d),
                        define(node, 9, "late"),
                    ],
                ));
            }
        }
    }

    #[test]
    fn historical_limit_curve_cannot_publish_oversized_replacement() {
        let dir = TestDir::new();
        let path = dir.0.join("wal.qlog");
        let mut curve = serde_json::json!({"event_ordinal":2,"origin":"remote","model":"","pool":PoolCode::Codex,
            "stats":{"step_count":1,"sum_prefill_ubp":1,"sum_decode_ubp_per_s":1,"sum_dt_ds":15}});
        curve["model"] = "m"
            .repeat(MAX_WAL_RECORD_BYTES - 1 - curve.to_string().len())
            .into();
        let mut body = vec![WAL_REC_CURVE];
        serde_json::to_writer(&mut body, &curve).unwrap();
        assert_eq!(body.len(), MAX_WAL_RECORD_BYTES);
        let original = wal(2, vec![AppendOnlyStore::encode_debit_body(&debit(1)), body]);
        fs::write(&path, &original).unwrap();
        let mut st = dir.boot();
        assert_eq!(fs::read(dir.0.join("wal.qlog.v2.bak")).unwrap(), original);
        let before = fs::read(&path).unwrap();
        assert_eq!(
            st.store
                .compact_debits_transactionally("large", &st.uncompacted_debits, &st.interner, &[])
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read_dir(&st.store.archive_dir).unwrap().count(), 0);
        drop(st);
        assert_eq!(dir.boot().debits.len(), 1);
    }

    #[test]
    fn staged_suffix_rejects_corruption_and_defers_relay_changes() {
        let dir = crate::regression::TestDir::new();
        let mut node = dir.boot();
        let mut wal = node
            .store
            .wal_rewrite()
            .stage(&node.interner, &[], &[])
            .unwrap();
        let before = fs::read(&wal.file.path).unwrap();
        node.record_anchor(
            crate::regression::reading(PoolCode::Codex, 1000., 80.),
            true,
            true,
        );
        assert!(!wal.matches(&node.store));
        *node.store.pending_wal_bytes.last_mut().unwrap() ^= 1;
        assert!(wal.append_admissions(&node.store).is_err());
        *node.store.pending_wal_bytes.last_mut().unwrap() ^= 1;
        node.store
            .stage_relay_upgrade(node.persisted_anchors[0].event_ordinal, 2, false);
        wal.append_admissions(&node.store).unwrap();
        assert!(!wal.matches(&node.store));
        assert_eq!(fs::read(&wal.file.path).unwrap(), before);
    }

    #[test]
    fn invalid_replacement_never_overwrites_existing_wal() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.store.flush_wal().unwrap();
        let before = fs::read(&st.store.wal_path).unwrap();
        assert!(AppendOnlyStore::try_frame_record(&mut Vec::new(), &[]).is_err());
        assert!(st.store.replace_wal(&before[..before.len() - 1]).is_err());
        assert!(st.store.replace_wal(&wal(3, vec![vec![255]])).is_err());
        for (ordinals, expected) in [
            (vec![0], "zero WAL ordinal"),
            (vec![1, 1], "duplicate WAL ordinal 1"),
            (vec![u64::MAX], "ordinal overflow"),
        ] {
            let bytes = debit_wal(&ordinals);
            assert_eq!(
                st.store.replace_wal(&bytes).unwrap_err().to_string(),
                expected
            );
            assert_eq!(fs::read(&st.store.wal_path).unwrap(), before);
            assert_eq!(rejected(bytes), expected);
        }
        assert_eq!(fs::read(&st.store.wal_path).unwrap(), before);
    }

    fn debit_wal(ordinals: &[u64]) -> Vec<u8> {
        let mut bodies = vec![
            AppendOnlyStore::encode_dict_body(true, 1, "origin"),
            AppendOnlyStore::encode_dict_body(false, 1, "gpt-5"),
        ];
        for &ord in ordinals {
            bodies.push(AppendOnlyStore::encode_debit_body(&debit(ord)));
        }
        wal(3, bodies)
    }

    #[test]
    fn valid_replacement_replays_distinct_ordinals() {
        let dir = TestDir::new();
        let mut store = AppendOnlyStore::open(&dir.0, 0.0, true).unwrap();
        store.replace_wal(&debit_wal(&[41, 42])).unwrap();
        let replay = store
            .replay_all_ordered(&mut StringInterner::new())
            .unwrap();
        assert_eq!(
            replay
                .events
                .iter()
                .map(WalEvent::ordinal)
                .collect::<Vec<_>>(),
            [41, 42]
        );
    }

    #[test]
    fn r17_03_relay_upgrade_survives_archive_publication_before_wal_replacement() {
        for archived_ttl in [0, 3] {
            let dir = TestDir::new();
            let mut store = AppendOnlyStore::open(&dir.0, 0.0, true).unwrap();
            let mut d = ColumnarDebitRecord {
                source_version: Some((1, 9)),
                relay_ttl: Some(0),
                ..debit(42)
            };
            store.stage_dict_define(true, 1, "origin");
            store.stage_debit(&d);
            store.stage_relay_upgrade(42, 3, true);
            store.flush_wal().unwrap();
            // Compression can snapshot the debit on either side of the upgrade.
            d.relay_ttl = Some(archived_ttl);
            fs::write(
                store.archive_dir.join("batch-42.qblk.zst"),
                compress_columnar_debits(&[d.clone()], 1).unwrap(),
            )
            .unwrap();
            let mut dict = StringInterner::new();
            d.relay_ttl = Some(3);
            for _ in 0..2 {
                let replay = store.replay_all_ordered(&mut dict).unwrap();
                assert!(matches!(&replay.events[..], [WalEvent::Archived(a)] if *a == d));
                store.compact_anchors_only(&dict, &[]).unwrap();
            }
        }
    }

    #[test]
    fn archive_allows_only_one_matching_wal_debit() {
        let dir = TestDir::new();
        let mut store = AppendOnlyStore::open(&dir.0, 0.0, true).unwrap();
        fs::write(
            store.archive_dir.join("batch-42.qblk.zst"),
            compress_columnar_debits(&[debit(42)], 1).unwrap(),
        )
        .unwrap();
        fs::write(&store.wal_path, debit_wal(&[42])).unwrap();
        let replay = store
            .replay_all_ordered(&mut StringInterner::new())
            .unwrap();
        assert!(matches!(&replay.events[..], [WalEvent::Archived(d)] if d == &debit(42)));
        let duplicate = debit_wal(&[42, 42]);
        fs::write(&store.wal_path, &duplicate).unwrap();
        let err = store
            .replay_all_ordered(&mut StringInterner::new())
            .err()
            .unwrap();
        assert_eq!(err.to_string(), "duplicate WAL ordinal 42");
        assert_eq!(fs::read(&store.wal_path).unwrap(), duplicate);
    }

    #[test]
    fn qwl2_upgrade_and_dictionary_exhaustion_survive_restart() {
        let dir = TestDir::new();
        let define = AppendOnlyStore::encode_dict_body;
        let path = dir.0.join("wal.qlog");
        let bytes = wal(
            2,
            vec![
                define(true, u16::MAX - 1, "near"),
                define(false, u16::MAX - 1, "near"),
                AppendOnlyStore::encode_debit_body(&debit(1)),
            ],
        );
        fs::write(&path, &bytes).unwrap();
        let mut st = dir.boot();
        assert_eq!(st.debits.len(), 1);
        assert!(fs::read(&path).unwrap().starts_with(WAL_MAGIC));
        assert_eq!(fs::read(dir.0.join("wal.qlog.v2.bak")).unwrap(), bytes);
        assert_eq!(st.interner.intern_node("last").unwrap(), (u16::MAX, true));
        assert_eq!(st.interner.intern_model("last").unwrap(), (u16::MAX, true));
        for node in [true, false] {
            st.store.stage_dict_define(node, u16::MAX, "last");
        }
        assert!(st.interner.intern_node("overflow").is_err());
        assert!(st.interner.intern_model("overflow").is_err());
        st.store.flush_wal().unwrap();
        drop(st);
        let mut st = dir.boot();
        assert!(st.interner.intern_node("overflow").is_err());
        assert!(st.interner.intern_model("overflow").is_err());
        assert_eq!(st.interner.intern_model("last").unwrap(), (u16::MAX, false));
        assert_eq!(st.interner.node_name(u16::MAX), Some("last"));
    }
}
