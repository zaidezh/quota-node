//! Crash-Safe Append-Only WAL (CRC32 + Tail Truncation + `sync_data`) & Transactional Columnar Zstd Archiver
//!
//! Guarantees:
//! - Exclusive single-writer data-directory lock (prevents daemon + `--stdio-peer` WAL corruption).
//! - CRC32-framed WAL (`QWL2`) with explicit monotonic `event_ordinal` preserving exact anchor/debit ordering.
//! - Automatic corrupt-tail truncation on startup before accepting any new writes.
//! - Transactional compaction: atomically writes `.qblk.zst` (`sync_data`), then atomically rewrites `wal.qlog`
//!   removing compacted debits, plus ordinal deduplication on replay -> zero double-counting across restarts.

use crate::codec::{
    compress_columnar_debits, decompress_columnar_debits, read_svarint, read_uvarint,
    write_svarint, write_uvarint, ColumnarDebitRecord, PoolCode, StringInterner,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const WAL_MAGIC_V2: &[u8; 4] = b"QWL2";
const WAL_REC_DEBIT: u8 = 1;
const WAL_REC_ANCHOR: u8 = 2;
const WAL_REC_DICT: u8 = 3;

/// Standard IEEE CRC32 (pure Rust, zero external crate dependencies)
fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320u32 & mask);
        }
    }
    !crc
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AnchorRecord {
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
    Anchor(AnchorRecord),
}

impl WalEvent {
    pub fn ordinal(&self) -> u64 {
        match self {
            Self::Debit(d) => d.event_ordinal,
            Self::Anchor(a) => a.event_ordinal,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchiveBlockInfo {
    pub file_name: String,
    pub day_tag: String,
    pub records: usize,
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
    path: PathBuf,
}

impl DirLock {
    pub fn acquire(data_dir: &Path) -> std::io::Result<Self> {
        fs::create_dir_all(data_dir)?;
        let path = data_dir.join("quota-node.lock");
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let mut file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .share_mode(0) // Exclusive: fails immediately if another process holds this data_dir!
                .open(&path)?;
            let _ = file.set_len(0);
            let _ = write!(file, "{}", std::process::id());
            return Ok(Self { _file: file, path });
        }
        #[cfg(not(windows))]
        {
            // On Unix, use atomic O_CREAT|O_EXCL check with stale-PID detection
            if let Ok(mut f) = OpenOptions::new().create_new(true).write(true).open(&path) {
                let _ = write!(f, "{}", std::process::id());
                return Ok(Self { _file: f, path });
            }
            // Check if recorded PID is still alive
            if let Ok(txt) = fs::read_to_string(&path) {
                if let Ok(pid) = txt.trim().parse::<u32>() {
                    if Path::new(&format!("/proc/{pid}")).exists() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            format!("data_dir '{}' is already locked by PID {pid}", data_dir.display()),
                        ));
                    }
                }
            }
            let _ = fs::remove_file(&path);
            let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&path)?;
            let _ = write!(f, "{}", std::process::id());
            Ok(Self { _file: f, path })
        }
    }
}

impl Drop for DirLock {
    fn drop(&mut self) {
        #[cfg(not(windows))]
        let _ = fs::remove_file(&self.path);
        let _ = &self.path;
    }
}

pub struct AppendOnlyStore {
    wal_path: PathBuf,
    archive_dir: PathBuf,
    _lock: Option<DirLock>,
    pending_wal_bytes: Vec<u8>,
    pending_records: usize,
    next_ordinal: u64,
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
        let wal_size = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        let mut store = Self {
            wal_path: wal_path.clone(),
            archive_dir,
            _lock: lock,
            pending_wal_bytes: Vec::with_capacity(1024),
            pending_records: 0,
            next_ordinal: 1,
            metrics: StorageMetrics {
                wal_path: wal_path.to_string_lossy().to_string(),
                wal_size_bytes: wal_size,
                boot_started_unix: now_unix,
                ..Default::default()
            },
        };
        store.refresh_archive_inventory();
        Ok(store)
    }

    pub fn alloc_ordinal(&mut self) -> u64 {
        let o = self.next_ordinal;
        self.next_ordinal = self.next_ordinal.saturating_add(1);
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
        rec.push(WAL_REC_DEBIT);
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
        rec
    }

    fn encode_anchor_body(a: &AnchorRecord) -> Vec<u8> {
        let mut rec = Vec::with_capacity(56);
        rec.push(WAL_REC_ANCHOR);
        write_uvarint(&mut rec, a.event_ordinal);
        write_svarint(&mut rec, (a.ts_sec * 10.0).round() as i64);
        rec.push(a.pool as u8);
        write_svarint(&mut rec, (a.rem_pct * 100_000.0).round() as i64);
        write_svarint(
            &mut rec,
            a.window_5h_pct
                .map(|v| (v * 100_000.0).round() as i64)
                .unwrap_or(-1),
        );
        write_svarint(&mut rec, a.reset_ts_sec);
        write_svarint(
            &mut rec,
            a.credits.map(|v| (v * 100.0).round() as i64).unwrap_or(-1),
        );
        let ob = a.origin_node.as_bytes();
        write_uvarint(&mut rec, ob.len() as u64);
        rec.extend_from_slice(ob);
        rec
    }

    fn frame_record(buf: &mut Vec<u8>, body: &[u8]) {
        write_uvarint(buf, body.len() as u64);
        let crc = crc32_ieee(body);
        buf.extend_from_slice(&crc.to_le_bytes());
        buf.extend_from_slice(body);
    }

    pub fn stage_dict_define(&mut self, is_node: bool, id: u16, name: &str) {
        let body = Self::encode_dict_body(is_node, id, name);
        self.push_framed(&body);
    }

    pub fn stage_debit(&mut self, r: &ColumnarDebitRecord) {
        let body = Self::encode_debit_body(r);
        self.push_framed(&body);
    }

    pub fn stage_anchor(&mut self, a: &AnchorRecord) {
        let body = Self::encode_anchor_body(a);
        self.push_framed(&body);
    }

    fn push_framed(&mut self, body: &[u8]) {
        Self::frame_record(&mut self.pending_wal_bytes, body);
        self.pending_records += 1;
        self.metrics.wal_records_buffered = self.pending_records;
    }

    pub fn clear_staged(&mut self) {
        self.pending_wal_bytes.clear();
        self.pending_records = 0;
        self.metrics.wal_records_buffered = 0;
    }

    /// Durable batched sequential WAL append with `sync_data()` and rollback-on-partial-write!
    pub fn flush_wal(&mut self) -> std::io::Result<usize> {
        if self.pending_wal_bytes.is_empty() {
            return Ok(0);
        }
        let res = (|| -> std::io::Result<usize> {
            let mut fh = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .open(&self.wal_path)?;
            let start_len = fh.seek(SeekFrom::End(0))?;
            let need_header = start_len == 0;
            let mut written = 0usize;
            if let Err(e) = (|| -> std::io::Result<()> {
                if need_header {
                    fh.write_all(WAL_MAGIC_V2)?;
                    written += WAL_MAGIC_V2.len();
                }
                fh.write_all(&self.pending_wal_bytes)?;
                written += self.pending_wal_bytes.len();
                fh.sync_data()?;
                Ok(())
            })() {
                // Roll back partial tail so subsequent retries never leave corrupt prefix bytes!
                let _ = fh.set_len(start_len);
                let _ = fh.sync_data();
                return Err(e);
            }
            Ok(written)
        })();

        match res {
            Ok(written) => {
                self.pending_wal_bytes.clear();
                self.pending_records = 0;
                self.metrics.wal_records_buffered = 0;
                self.metrics.wal_bytes_written_session += written as u64;
                self.metrics.wal_writes_session += 1;
                self.metrics.wal_size_bytes = fs::metadata(&self.wal_path).map(|m| m.len()).unwrap_or(0);
                self.metrics.last_io_error = None;
                Ok(written)
            }
            Err(e) => {
                self.metrics.last_io_error = Some(e.to_string());
                Err(e)
            }
        }
    }

    /// Replay archives + WAL into ONE unified, CRC32-verified, deduplicated, ordinal-ordered event stream!
    /// Automatically truncates any partial/corrupt WAL tail before accepting new appends.
    pub fn replay_all_ordered(&mut self, interner: &mut StringInterner) -> Vec<WalEvent> {
        let mut events: Vec<WalEvent> = Vec::new();
        let mut seen_debit_ordinals: HashSet<u64> = HashSet::new();
        let mut max_ord = 0u64;
        self.metrics.corrupt_archive_files.clear();

        // 1. Load compressed columnar v3 archive blocks first
        if let Ok(rd) = fs::read_dir(&self.archive_dir) {
            let mut paths: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("zst"))
                .collect();
            paths.sort();
            for p in paths {
                let fname = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("unknown")
                    .to_string();
                match fs::read(&p).and_then(|b| decompress_columnar_debits(&b)) {
                    Ok(recs) => {
                        for r in recs {
                            if seen_debit_ordinals.insert(r.event_ordinal) {
                                max_ord = max_ord.max(r.event_ordinal);
                                events.push(WalEvent::Debit(r));
                            }
                        }
                    }
                    Err(_) => {
                        self.metrics.corrupt_archive_files.push(fname);
                    }
                }
            }
        }

        // 2. Replay CRC32-verified WAL & truncate any partial/corrupt tail!
        if let Ok(mut fh) = OpenOptions::new().read(true).write(true).open(&self.wal_path) {
            let mut buf = Vec::new();
            if fh.read_to_end(&mut buf).is_ok() && buf.len() >= 4 && &buf[0..4] == WAL_MAGIC_V2 {
                let mut pos = 4usize;
                let mut last_valid_offset = 4usize;
                while pos < buf.len() {
                    let Some(len) = read_uvarint(&buf, &mut pos) else {
                        break;
                    };
                    if pos + 4 > buf.len() {
                        break;
                    }
                    let expected_crc = u32::from_le_bytes([
                        buf[pos],
                        buf[pos + 1],
                        buf[pos + 2],
                        buf[pos + 3],
                    ]);
                    pos += 4;
                    let end = pos.saturating_add(len as usize);
                    if end > buf.len() {
                        break;
                    }
                    let rec = &buf[pos..end];
                    if crc32_ieee(rec) != expected_crc {
                        break; // Corrupt tail frame -> stop & truncate here!
                    }
                    pos = end;
                    last_valid_offset = end;

                    if rec.is_empty() {
                        continue;
                    }
                    let mut rp = 1usize;
                    match rec[0] {
                        WAL_REC_DICT => {
                            let is_node = rec.get(rp).copied().unwrap_or(0) != 0;
                            rp += 1;
                            if let (Some(id), Some(nlen)) =
                                (read_uvarint(rec, &mut rp), read_uvarint(rec, &mut rp))
                            {
                                if let Some(sl) = rec.get(rp..rp + nlen as usize) {
                                    let name = String::from_utf8_lossy(sl).to_string();
                                    interner.register_local_wal_dict(is_node, id as u16, name);
                                }
                            }
                        }
                        WAL_REC_DEBIT => {
                            if let (
                                Some(ord),
                                Some(ts_ds),
                                Some(origin_id),
                                Some(pool_b),
                                Some(model_id),
                                Some(elapsed_ds),
                                Some(actual_ubp),
                                Some(pred_ubp),
                                Some(pf_share),
                                Some(tok),
                            ) = (
                                read_uvarint(rec, &mut rp),
                                read_svarint(rec, &mut rp),
                                read_uvarint(rec, &mut rp),
                                rec.get(rp).copied().map(|b| {
                                    rp += 1;
                                    b
                                }),
                                read_uvarint(rec, &mut rp),
                                read_uvarint(rec, &mut rp),
                                read_svarint(rec, &mut rp),
                                read_svarint(rec, &mut rp),
                                read_uvarint(rec, &mut rp),
                                read_uvarint(rec, &mut rp),
                            ) {
                                if seen_debit_ordinals.insert(ord) {
                                    max_ord = max_ord.max(ord);
                                    events.push(WalEvent::Debit(ColumnarDebitRecord {
                                        event_ordinal: ord,
                                        ts_ds,
                                        origin_id: origin_id as u16,
                                        pool: PoolCode::from_u8_lossy(pool_b),
                                        model_id: model_id as u16,
                                        elapsed_ds: elapsed_ds as u32,
                                        actual_ubp,
                                        pred_ubp,
                                        prefill_share_permille: pf_share as u16,
                                        equiv_out_tokens: tok,
                                    }));
                                }
                            }
                        }
                        WAL_REC_ANCHOR => {
                            if let (
                                Some(ord),
                                Some(ts_ds),
                                Some(pool_b),
                                Some(rem_ubp),
                                Some(w5_ubp),
                                Some(reset_ts),
                                Some(cred_x100),
                                Some(olen),
                            ) = (
                                read_uvarint(rec, &mut rp),
                                read_svarint(rec, &mut rp),
                                rec.get(rp).copied().map(|b| {
                                    rp += 1;
                                    b
                                }),
                                read_svarint(rec, &mut rp),
                                read_svarint(rec, &mut rp),
                                read_svarint(rec, &mut rp),
                                read_svarint(rec, &mut rp),
                                read_uvarint(rec, &mut rp),
                            ) {
                                let origin_node = rec
                                    .get(rp..rp + olen as usize)
                                    .map(|s| String::from_utf8_lossy(s).to_string())
                                    .unwrap_or_default();
                                let reset_time = if reset_ts > 0 {
                                    chrono::DateTime::from_timestamp(reset_ts, 0)
                                        .map(|dt| dt.to_rfc3339())
                                } else {
                                    None
                                };
                                max_ord = max_ord.max(ord);
                                events.push(WalEvent::Anchor(AnchorRecord {
                                    event_ordinal: ord,
                                    ts_sec: ts_ds as f64 / 10.0,
                                    pool: PoolCode::from_u8_lossy(pool_b),
                                    rem_pct: rem_ubp as f64 / 100_000.0,
                                    server_rem_int: Some((rem_ubp as f64 / 100_000.0).round()),
                                    window_5h_pct: if w5_ubp >= 0 {
                                        Some(w5_ubp as f64 / 100_000.0)
                                    } else {
                                        None
                                    },
                                    reset_time,
                                    reset_ts_sec: reset_ts,
                                    credits: if cred_x100 >= 0 {
                                        Some(cred_x100 as f64 / 100.0)
                                    } else {
                                        None
                                    },
                                    origin_node,
                                }));
                            }
                        }
                        _ => {}
                    }
                }
                // Truncate any partial/corrupt tail so future appends land cleanly!
                if (last_valid_offset as u64) < buf.len() as u64 {
                    let lost = buf.len() as u64 - last_valid_offset as u64;
                    if fh.set_len(last_valid_offset as u64).is_ok() {
                        let _ = fh.sync_data();
                        self.metrics.wal_repaired_tail_bytes = lost;
                        self.metrics.wal_size_bytes = last_valid_offset as u64;
                    }
                }
            }
        }

        self.next_ordinal = max_ord.saturating_add(1).max(1);
        events.sort_by_key(|e| e.ordinal());
        events
    }
}

/// CPU-bound pre-compressed archive payload (safe to build inside `spawn_blocking` without holding `NodeState` lock).
pub struct PreparedArchiveBlock {
    pub day_tag: String,
    pub file_name: String,
    pub max_archived_ord: u64,
    pub record_count: usize,
    pub compressed: Vec<u8>,
    pub raw_json_bytes: u64,
}

impl AppendOnlyStore {
    /// Pre-compress columnar debits off-lock (`P1-29`).
    pub fn prepare_archive_block(
        day_tag: &str,
        records: &[ColumnarDebitRecord],
    ) -> std::io::Result<PreparedArchiveBlock> {
        let compressed = compress_columnar_debits(records, 15)?;
        let raw_json_bytes = serde_json::to_vec(records)
            .map(|v| v.len() as u64)
            .unwrap_or(1);
        let max_archived_ord = records.iter().map(|r| r.event_ordinal).max().unwrap_or(0);
        let file_name = format!("{day_tag}-{max_archived_ord}.qblk.zst");
        Ok(PreparedArchiveBlock {
            day_tag: day_tag.to_string(),
            file_name,
            max_archived_ord,
            record_count: records.len(),
            compressed,
            raw_json_bytes,
        })
    }

    /// Commit a pre-compressed archive block atomically and rewrite WAL keeping dicts, anchors, and any newer `remaining_debits`.
    pub fn commit_prepared_block(
        &mut self,
        prepared: PreparedArchiveBlock,
        interner: &StringInterner,
        anchors: &[AnchorRecord],
        remaining_debits: &[ColumnarDebitRecord],
    ) -> std::io::Result<ArchiveBlockInfo> {
        let target = self.archive_dir.join(&prepared.file_name);
        let tmp = self.archive_dir.join(format!("{}.tmp", prepared.file_name));
        {
            let mut fh = File::create(&tmp)?;
            fh.write_all(&prepared.compressed)?;
            fh.sync_data()?;
        }
        fs::rename(&tmp, &target)?;

        // Atomically rewrite wal.qlog retaining dicts + anchors + any debits newer than max_archived_ord!
        let wal_tmp = self.wal_path.with_extension("qlog.tmp");
        let mut new_wal = Vec::with_capacity(4096);
        new_wal.extend_from_slice(WAL_MAGIC_V2);
        for (id, name) in interner.all_nodes() {
            Self::frame_record(&mut new_wal, &Self::encode_dict_body(true, id, &name));
        }
        for (id, name) in interner.all_models() {
            Self::frame_record(&mut new_wal, &Self::encode_dict_body(false, id, &name));
        }
        for a in anchors {
            Self::frame_record(&mut new_wal, &Self::encode_anchor_body(a));
        }
        for r in remaining_debits {
            Self::frame_record(&mut new_wal, &Self::encode_debit_body(r));
        }
        {
            let mut fh = File::create(&wal_tmp)?;
            fh.write_all(&new_wal)?;
            fh.sync_data()?;
        }
        fs::rename(&wal_tmp, &self.wal_path)?;
        self.clear_staged();
        self.metrics.wal_size_bytes = new_wal.len() as u64;

        let comp_bytes = prepared.compressed.len() as u64;
        let ratio = if comp_bytes > 0 {
            prepared.raw_json_bytes as f64 / comp_bytes as f64
        } else {
            1.0
        };
        let info = ArchiveBlockInfo {
            file_name: prepared.file_name,
            day_tag: prepared.day_tag,
            records: prepared.record_count,
            compressed_bytes: comp_bytes,
            raw_json_est_bytes: prepared.raw_json_bytes,
            ratio,
        };
        self.refresh_archive_inventory();
        Ok(info)
    }

    /// Transactional compaction convenience wrapper (sync tests & CLI).
    pub fn compact_debits_transactionally(
        &mut self,
        day_tag: &str,
        records: &[ColumnarDebitRecord],
        interner: &StringInterner,
        anchors: &[AnchorRecord],
    ) -> std::io::Result<ArchiveBlockInfo> {
        let prepared = Self::prepare_archive_block(day_tag, records)?;
        self.commit_prepared_block(prepared, interner, anchors, &[])
    }
}

impl AppendOnlyStore {

    pub fn refresh_archive_inventory(&mut self) {
        let mut blocks = Vec::new();
        let mut total_comp = 0u64;
        let mut total_raw = 0u64;
        if let Ok(rd) = fs::read_dir(&self.archive_dir) {
            let mut paths: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("zst"))
                .collect();
            paths.sort();
            for p in paths {
                let comp = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                let fname = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("block")
                    .to_string();
                let day_tag = fname.trim_end_matches(".qblk.zst").to_string();
                let recs_res = fs::read(&p).and_then(|b| decompress_columnar_debits(&b));
                let (recs, raw_est) = match recs_res {
                    Ok(v) => {
                        let raw_b = serde_json::to_vec(&v).map(|j| j.len() as u64).unwrap_or(0);
                        (v.len(), raw_b)
                    }
                    Err(_) => (0, 0),
                };
                total_comp += comp;
                total_raw += raw_est;
                let ratio = if comp > 0 && raw_est > 0 {
                    raw_est as f64 / comp as f64
                } else {
                    0.0
                };
                blocks.push(ArchiveBlockInfo {
                    file_name: fname,
                    day_tag,
                    records: recs,
                    compressed_bytes: comp,
                    raw_json_est_bytes: raw_est,
                    ratio,
                });
            }
        }
        self.metrics.archive_blocks = blocks;
        self.metrics.archive_total_compressed_bytes = total_comp;
        self.metrics.archive_total_raw_est_bytes = total_raw;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut r = [0u8; 4];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut r);
        let p = std::env::temp_dir().join(format!("qnode_{tag}_{:02x}{:02x}{:02x}{:02x}", r[0], r[1], r[2], r[3]));
        let _ = fs::create_dir_all(&p);
        p
    }

    #[test]
    fn test_wal_crc_truncates_corrupt_tail_and_recovers() {
        let dir = temp_dir("wal_crc");
        let mut interner = StringInterner::new();
        let (oid, _) = interner.intern_node("NODE-1");
        {
            let mut store = AppendOnlyStore::open(&dir, 1000.0, true).unwrap();
            let o1 = store.alloc_ordinal();
            store.stage_debit(&ColumnarDebitRecord {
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
            let mut fh = OpenOptions::new().append(true).open(dir.join("wal.qlog")).unwrap();
            fh.write_all(&[0x33, 0xDE, 0xAD, 0xBE, 0xEF, 0x01]).unwrap();
        }

        // Reopen: must recover valid record, truncate the 6 corrupt tail bytes, and allow clean new appends!
        {
            let mut store = AppendOnlyStore::open(&dir, 1001.0, true).unwrap();
            let mut int2 = StringInterner::new();
            let evs = store.replay_all_ordered(&mut int2);
            assert_eq!(evs.len(), 1);
            assert_eq!(store.metrics.wal_repaired_tail_bytes, 6);

            let o2 = store.alloc_ordinal();
            assert_eq!(o2, 2);
            store.stage_debit(&ColumnarDebitRecord {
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
        let evs3 = store3.replay_all_ordered(&mut int3);
        assert_eq!(evs3.len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_compaction_and_restart_zero_duplication_and_exact_same_ts_order() {
        let dir = temp_dir("compact_dedup");
        let mut interner = StringInterner::new();
        let (oid, _) = interner.intern_node("NODE-A");

        let mut debits = Vec::new();
        let mut anchors = Vec::new();
        {
            let mut store = AppendOnlyStore::open(&dir, 1000.0, true).unwrap();
            // Same decisecond timestamp: Anchor(80%) -> Debit(-0.02%) -> Anchor(79%) -> Debit(-0.03%)
            let o1 = store.alloc_ordinal();
            let a1 = AnchorRecord {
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
            store.compact_debits_transactionally("2026-12-20", &debits, &interner, &anchors).unwrap();
            store.compact_debits_transactionally("2026-12-20", &debits, &interner, &anchors).unwrap();
        }

        // Restart & replay: must yield EXACTLY 4 events in EXACT ordinal order 1, 2, 3, 4 -> final balance 78.97%!
        let mut store2 = AppendOnlyStore::open(&dir, 1005.0, true).unwrap();
        let mut int2 = StringInterner::new();
        let evs = store2.replay_all_ordered(&mut int2);
        assert_eq!(evs.len(), 4, "Compaction + restart must never duplicate debits");
        let ords: Vec<u64> = evs.iter().map(|e| e.ordinal()).collect();
        assert_eq!(ords, vec![1, 2, 3, 4], "Exact interleaved ordinal order must be preserved");
        let mut bal = 0.0f64;
        for ev in evs {
            match ev {
                WalEvent::Anchor(a) => bal = a.rem_pct,
                WalEvent::Debit(d) => bal -= d.actual_ubp as f64 / 100_000.0,
            }
        }
        assert!((bal - 78.97).abs() < 1e-6, "Expected exact 78.97%, got {bal}");
        let _ = fs::remove_dir_all(&dir);
    }
}
