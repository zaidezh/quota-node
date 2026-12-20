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
    MAX_ARCHIVE_BLOCK_RECORDS,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const WAL_MAGIC_V2: &[u8; 4] = b"QWL2";
const WAL_REC_DEBIT: u8 = 1;
const WAL_REC_ANCHOR: u8 = 2;
const WAL_REC_DICT: u8 = 3;
const WAL_REC_EXACT_ANCHOR: u8 = 4;
const WAL_REC_CURVE: u8 = 5;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CurveRecord {
    pub event_ordinal: u64,
    pub origin: String,
    pub model: String,
    pub pool: PoolCode,
    pub stats: crate::fitting::OriginFitStats,
}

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

fn publish(
    path: &Path,
    bytes: &[u8],
    verify: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let result = (|| {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        verify(&tmp)?;
        fs::rename(&tmp, path)?;
        sync_dir(path.parent().unwrap())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

pub struct ReplayResult {
    pub events: Vec<WalEvent>,
}

pub struct AppendOnlyStore {
    wal_path: PathBuf,
    archive_dir: PathBuf,
    _lock: Option<DirLock>,
    pending_wal_bytes: Vec<u8>,
    pending_records: usize,
    next_ordinal: u64,
    writable: bool,
    curves: Vec<CurveRecord>,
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
            wal_path: wal_path.clone(),
            archive_dir,
            _lock: lock,
            pending_wal_bytes: Vec::with_capacity(1024),
            pending_records: 0,
            next_ordinal: 1,
            curves: Vec::new(),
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
        // Preserve fractional timestamps, display fields and optional values exactly.
        let mut rec = vec![WAL_REC_EXACT_ANCHOR];
        serde_json::to_writer(&mut rec, a).expect("anchor serialization to Vec");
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

    fn encode_curve_body(curve: &CurveRecord) -> Vec<u8> {
        let mut body = vec![WAL_REC_CURVE];
        serde_json::to_writer(&mut body, curve).expect("curve serialization to Vec");
        body
    }

    pub fn stage_curve(&mut self, curve: CurveRecord) {
        self.push_framed(&Self::encode_curve_body(&curve));
        self.curves.push(curve);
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

    /// Durable batched sequential WAL append with `sync_data()` and rollback-on-partial-write!
    pub fn flush_wal(&mut self) -> std::io::Result<usize> {
        if !self.writable {
            return Err(invalid("WAL recovery required before append"));
        }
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
            if start_len != self.metrics.wal_size_bytes {
                return Err(invalid("WAL length changed since recovery"));
            }
            if !need_header {
                fh.rewind()?;
                let mut magic = [0; 4];
                fh.read_exact(&mut magic)?;
                if &magic != WAL_MAGIC_V2 {
                    return Err(invalid("invalid WAL header during append"));
                }
                fh.seek(SeekFrom::End(0))?;
            }
            let mut written = 0usize;
            if let Err(e) = (|| -> std::io::Result<()> {
                if need_header {
                    fh.write_all(WAL_MAGIC_V2)?;
                    written += WAL_MAGIC_V2.len();
                }
                fh.write_all(&self.pending_wal_bytes)?;
                written += self.pending_wal_bytes.len();
                fh.sync_data()?;
                if need_header {
                    sync_dir(self.wal_path.parent().unwrap())?;
                }
                Ok(())
            })() {
                // Roll back partial tail so subsequent retries never leave corrupt prefix bytes!
                self.writable = false;
                fh.set_len(start_len)?;
                fh.sync_all()?;
                self.writable = true;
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
                self.metrics.wal_size_bytes += written as u64;
                self.metrics.last_io_error = None;
                Ok(written)
            }
            Err(e) => {
                self.metrics.last_io_error = Some(e.to_string());
                Err(e)
            }
        }
    }

    pub fn replay_all_ordered(
        &mut self,
        interner: &mut StringInterner,
    ) -> io::Result<ReplayResult> {
        self.writable = false;
        let mut ordered = BTreeMap::new();
        self.curves.clear();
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
        if self.wal_path.try_exists()? {
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.wal_path)?;
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)?;
            self.metrics.wal_size_bytes = buf.len() as u64;
            if buf.starts_with(b"QWAL") {
                if !ordered.is_empty() {
                    return Err(invalid("ambiguous legacy WAL with v3 archives"));
                }
                let migrated = migrate_v1(&buf)?;
                drop(file);
                let backup = self.wal_path.with_extension("qlog.v1.bak");
                if backup.try_exists()? {
                    if fs::read(&backup)? != buf {
                        return Err(invalid("existing wal.qlog.v1.bak differs from legacy WAL"));
                    }
                } else {
                    publish(&backup, &buf, |_| Ok(()))?;
                }
                publish(&self.wal_path, &migrated, |_| Ok(()))?;
                eprintln!(
                    "[quota-node] migrated QWAL to QWL2; original retained as wal.qlog.v1.bak"
                );
                self.metrics.wal_size_bytes = migrated.len() as u64;
                buf = migrated;
                file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&self.wal_path)?;
            }
            if !buf.is_empty() && !buf.starts_with(WAL_MAGIC_V2) {
                return Err(invalid(
                    "short or unknown wal.qlog magic (expected QWL2 or QWAL)",
                ));
            }
            let mut pos = 4;
            while pos < buf.len() {
                let start = pos;
                let mut checksum_failure = false;
                let frame = read_uvarint(&buf, &mut pos).and_then(|len| {
                    let crc = u32::from_le_bytes(buf.get(pos..pos + 4)?.try_into().ok()?);
                    pos += 4;
                    let end = pos.checked_add(usize::try_from(len).ok()?)?;
                    let rec = buf.get(pos..end)?;
                    pos = end;
                    checksum_failure = crc32_ieee(rec) != crc;
                    (!checksum_failure).then_some(rec)
                });
                let Some(body) = frame else {
                    if checksum_failure && pos < buf.len() {
                        return Err(invalid(format!(
                            "WAL checksum failure at offset {start} before end of file"
                        )));
                    }
                    file.set_len(start as u64)?;
                    file.sync_all()?;
                    self.metrics.wal_repaired_tail_bytes = (buf.len() - start) as u64;
                    self.metrics.wal_size_bytes = start as u64;
                    break;
                };
                if let Some(event) = parse_body(body, None, interner)
                    .ok_or_else(|| invalid(format!("invalid WAL record at offset {start}")))?
                {
                    if let WalEvent::Curve(c) = &event {
                        self.curves.push(c.clone());
                    }
                    insert_event(&mut ordered, event)?;
                }
            }
        }
        self.next_ordinal = ordered
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| invalid("ordinal overflow"))?;
        self.writable = true;
        Ok(ReplayResult {
            events: ordered.into_values().collect(),
        })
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

fn insert_event(events: &mut BTreeMap<u64, WalEvent>, event: WalEvent) -> io::Result<()> {
    let ord = event.ordinal();
    if ord == 0 {
        return Err(invalid("zero WAL ordinal"));
    }
    if let Some(existing) = events.get(&ord) {
        match (existing, &event) {
            (WalEvent::Archived(a), WalEvent::Archived(b) | WalEvent::Debit(b)) if a == b => {
                return Ok(())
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
        dict.register_local_wal_dict(is_node, id, name);
        return Some(None);
    }
    if kind == WAL_REC_CURVE && legacy_ord.is_none() {
        return Some(Some(WalEvent::Curve(serde_json::from_slice(&b[p..]).ok()?)));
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
        WAL_REC_DEBIT => {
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
            WalEvent::Debit(ColumnarDebitRecord {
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

fn migrate_v1(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = WAL_MAGIC_V2.to_vec();
    let mut dict = StringInterner::new();
    let mut pos = 4;
    let mut ordinal = 1;
    while pos < bytes.len() {
        let error = || invalid("invalid legacy QWAL record; original left intact");
        let len = usize::try_from(read_uvarint(bytes, &mut pos).ok_or_else(error)?)
            .map_err(|_| error())?;
        let end = pos.checked_add(len).ok_or_else(error)?;
        let rec = bytes.get(pos..end).ok_or_else(error)?;
        let event = parse_body(rec, Some(ordinal), &mut dict).ok_or_else(error)?;
        let body = match event {
            None => rec.to_vec(),
            Some(WalEvent::Debit(d)) => AppendOnlyStore::encode_debit_body(&d),
            Some(WalEvent::Anchor(a)) => AppendOnlyStore::encode_anchor_body(&a),
            _ => return Err(error()),
        };
        AppendOnlyStore::frame_record(&mut out, &body);
        if rec[0] != WAL_REC_DICT {
            ordinal += 1;
        }
        pos = end;
    }
    Ok(out)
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
        compressed_bytes: len as u64,
        raw_json_est_bytes,
        ratio: raw_json_est_bytes as f64 / len.max(1) as f64,
    })
}

pub struct PreparedArchiveBlock {
    pub max_archived_ord: u64,
    pub first_ord: u64,
    chunks: Vec<(ArchiveBlockInfo, Vec<u8>, Vec<ColumnarDebitRecord>)>,
}

impl AppendOnlyStore {
    pub fn prepare_archive_block(
        day_tag: &str,
        records: &[ColumnarDebitRecord],
    ) -> io::Result<PreparedArchiveBlock> {
        if records.is_empty()
            || records
                .windows(2)
                .any(|w| w[0].event_ordinal >= w[1].event_ordinal)
        {
            return Err(invalid("expected ordered archive input"));
        }
        let mut chunks = Vec::new();
        for chunk in records.chunks(MAX_ARCHIVE_BLOCK_RECORDS) {
            let compressed = compress_columnar_debits(chunk, 15)?;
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

    pub fn commit_prepared_block(
        &mut self,
        prepared: PreparedArchiveBlock,
        interner: &StringInterner,
        anchors: &[AnchorRecord],
        remaining_debits: &[ColumnarDebitRecord],
    ) -> io::Result<Vec<ArchiveBlockInfo>> {
        self.flush_wal()?;
        let mut infos = Vec::new();
        for (info, bytes, records) in prepared.chunks {
            let path = self.archive_dir.join(&info.file_name);
            publish(&path, &bytes, |tmp| {
                if decompress_columnar_debits(&fs::read(tmp)?)? != records {
                    return Err(invalid("archive read-back mismatch"));
                }
                Ok(())
            })?;
            self.cache_block(info.clone());
            infos.push(info);
        }
        let mut new_wal = WAL_MAGIC_V2.to_vec();
        for (id, name) in interner.all_nodes() {
            Self::frame_record(&mut new_wal, &Self::encode_dict_body(true, id, &name));
        }
        for (id, name) in interner.all_models() {
            Self::frame_record(&mut new_wal, &Self::encode_dict_body(false, id, &name));
        }
        for c in &self.curves {
            Self::frame_record(&mut new_wal, &Self::encode_curve_body(c));
        }
        for a in anchors {
            Self::frame_record(&mut new_wal, &Self::encode_anchor_body(a));
        }
        for r in remaining_debits {
            Self::frame_record(&mut new_wal, &Self::encode_debit_body(r));
        }
        publish(&self.wal_path, &new_wal, |_| Ok(()))?;
        self.metrics.wal_size_bytes = new_wal.len() as u64;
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
        let prepared = Self::prepare_archive_block(day_tag, records)?;
        self.commit_prepared_block(prepared, interner, anchors, &[])
    }
}

#[cfg(test)]
mod tests {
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
            let mut fh = OpenOptions::new()
                .append(true)
                .open(dir.join("wal.qlog"))
                .unwrap();
            fh.write_all(&[0x33, 0xDE, 0xAD, 0xBE, 0xEF, 0x01]).unwrap();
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
            store
                .compact_debits_transactionally("2026-12-20", &debits, &interner, &anchors)
                .unwrap();
            store
                .compact_debits_transactionally("2026-12-20", &debits, &interner, &anchors)
                .unwrap();
        }

        // Restart & replay: must yield EXACTLY 4 events in EXACT ordinal order 1, 2, 3, 4 -> final balance 78.97%!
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
        let mut bal = 0.0f64;
        for ev in evs {
            match ev {
                WalEvent::Curve(_) => unreachable!(),
                WalEvent::Anchor(a) => bal = a.rem_pct,
                WalEvent::Archived(d) | WalEvent::Debit(d) => {
                    bal -= d.actual_ubp as f64 / 100_000.0
                }
            }
        }
        assert!(
            (bal - 78.97).abs() < 1e-6,
            "Expected exact 78.97%, got {bal}"
        );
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
        assert!(fs::read(path).unwrap().starts_with(WAL_MAGIC_V2));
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
        let mut prepared = AppendOnlyStore::prepare_archive_block("bad", &[debit(1)]).unwrap();
        // Valid Zstd, wrong contents: checking decompression alone is insufficient.
        prepared.chunks[0].1 = compress_columnar_debits(&[debit(2)], 1).unwrap();
        assert!(st
            .store
            .commit_prepared_block(prepared, &st.interner, &[], &[])
            .is_err());
        assert_eq!(fs::read(&st.store.wal_path).unwrap(), before);
        assert_eq!(fs::read_dir(&st.store.archive_dir).unwrap().count(), 0);
    }

    #[test]
    fn multi_chunk_limit_readback_and_newer_wal_suffix() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let records: Vec<_> = (1..=MAX_ARCHIVE_BLOCK_RECORDS as u64 + 1)
            .map(debit)
            .collect();
        assert!(compress_columnar_debits(&records, 1).is_err());
        let prepared = AppendOnlyStore::prepare_archive_block("batch", &records).unwrap();
        let newer = debit(records.len() as u64 + 1);
        for d in records.iter().chain([&newer]) {
            st.store.stage_debit(d);
        }
        let infos = st
            .store
            .commit_prepared_block(prepared, &st.interner, &[], std::slice::from_ref(&newer))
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
}
