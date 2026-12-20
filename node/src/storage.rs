//! Zero-Write-Amplification Storage Engine
//!
//! - Hot runtime state lives 100% in RAM (no periodic full-JSON rewrites, no heartbeat files!)
//! - Irreversible facts (debits & official anchors) append to compact binary WAL (`wal.qlog`)
//!   in small batched sequential writes (< 50 KB/hour under heavy 400 steps/hr workload!)
//! - Completed days rotate into Columnar Predictive-Residual + Zstd Level 15 blocks (`.qblk.zst`)

use crate::codec::{
    compress_columnar_debits, decompress_columnar_debits, read_svarint, read_uvarint,
    write_svarint, write_uvarint, ColumnarDebitRecord, PoolCode, StringInterner,
};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const WAL_MAGIC: &[u8; 4] = b"QWAL";
const WAL_REC_DEBIT: u8 = 1;
const WAL_REC_ANCHOR: u8 = 2;
const WAL_REC_DICT: u8 = 3;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnchorRecord {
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
    pub total_debits_in_ram: usize,
    pub total_anchors_in_ram: usize,
    pub archive_blocks: Vec<ArchiveBlockInfo>,
    pub archive_total_compressed_bytes: u64,
    pub archive_total_raw_est_bytes: u64,
    pub boot_started_unix: f64,
}

pub struct AppendOnlyStore {
    wal_path: PathBuf,
    archive_dir: PathBuf,
    pending_wal_bytes: Vec<u8>,
    pending_records: usize,
    pub metrics: StorageMetrics,
}

impl AppendOnlyStore {
    pub fn open(data_dir: &Path, now_unix: f64) -> Self {
        let _ = fs::create_dir_all(data_dir);
        let archive_dir = data_dir.join("archive");
        let _ = fs::create_dir_all(&archive_dir);
        let wal_path = data_dir.join("wal.qlog");
        let wal_size = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        let mut store = Self {
            wal_path: wal_path.clone(),
            archive_dir,
            pending_wal_bytes: Vec::with_capacity(1024),
            pending_records: 0,
            metrics: StorageMetrics {
                wal_path: wal_path.to_string_lossy().to_string(),
                wal_size_bytes: wal_size,
                boot_started_unix: now_unix,
                ..Default::default()
            },
        };
        store.refresh_archive_inventory();
        store
    }

    pub fn stage_dict_define(&mut self, is_node: bool, id: u16, name: &str) {
        let mut rec = Vec::with_capacity(8 + name.len());
        rec.push(WAL_REC_DICT);
        rec.push(if is_node { 1 } else { 0 });
        write_uvarint(&mut rec, id as u64);
        let b = name.as_bytes();
        write_uvarint(&mut rec, b.len() as u64);
        rec.extend_from_slice(b);
        self.push_framed(&rec);
    }

    pub fn stage_debit(&mut self, r: &ColumnarDebitRecord) {
        let mut rec = Vec::with_capacity(32);
        rec.push(WAL_REC_DEBIT);
        write_svarint(&mut rec, r.ts_ds);
        write_uvarint(&mut rec, r.origin_id as u64);
        rec.push(r.pool as u8);
        write_uvarint(&mut rec, r.model_id as u64);
        write_uvarint(&mut rec, r.elapsed_ds as u64);
        write_svarint(&mut rec, r.actual_ubp);
        write_svarint(&mut rec, r.pred_ubp);
        write_uvarint(&mut rec, r.equiv_out_tokens);
        self.push_framed(&rec);
    }

    pub fn stage_anchor(&mut self, a: &AnchorRecord) {
        let mut rec = Vec::with_capacity(48);
        rec.push(WAL_REC_ANCHOR);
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
        self.push_framed(&rec);
    }

    fn push_framed(&mut self, body: &[u8]) {
        write_uvarint(&mut self.pending_wal_bytes, body.len() as u64);
        self.pending_wal_bytes.extend_from_slice(body);
        self.pending_records += 1;
        self.metrics.wal_records_buffered = self.pending_records;
    }

    pub fn clear_staged(&mut self) {
        self.pending_wal_bytes.clear();
        self.pending_records = 0;
        self.metrics.wal_records_buffered = 0;
    }

    /// Flush buffered append-only records in a SINGLE sequential write! Zero full-file rewrite!
    pub fn flush_wal(&mut self) -> std::io::Result<usize> {
        if self.pending_wal_bytes.is_empty() {
            return Ok(0);
        }
        let need_header = !self.wal_path.exists()
            || fs::metadata(&self.wal_path).map(|m| m.len()).unwrap_or(0) == 0;
        let mut fh = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.wal_path)?;
        let mut written = 0usize;
        if need_header {
            fh.write_all(WAL_MAGIC)?;
            written += WAL_MAGIC.len();
        }
        fh.write_all(&self.pending_wal_bytes)?;
        written += self.pending_wal_bytes.len();
        fh.flush()?;

        self.pending_wal_bytes.clear();
        self.pending_records = 0;
        self.metrics.wal_records_buffered = 0;
        self.metrics.wal_bytes_written_session += written as u64;
        self.metrics.wal_writes_session += 1;
        self.metrics.wal_size_bytes = fs::metadata(&self.wal_path).map(|m| m.len()).unwrap_or(0);
        Ok(written)
    }

    /// Replay existing archive blocks + append-only WAL into memory on startup
    pub fn replay_all(
        &self,
        interner: &mut StringInterner,
    ) -> (Vec<ColumnarDebitRecord>, Vec<AnchorRecord>) {
        let mut debits = Vec::new();
        let mut anchors = Vec::new();

        // 1. Load compressed daily archive blocks first
        if let Ok(rd) = fs::read_dir(&self.archive_dir) {
            let mut paths: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("zst"))
                .collect();
            paths.sort();
            for p in paths {
                if let Ok(bytes) = fs::read(&p) {
                    if let Ok(mut recs) = decompress_columnar_debits(&bytes) {
                        debits.append(&mut recs);
                    }
                }
            }
        }

        // 2. Replay append-only WAL
        if let Ok(mut fh) = File::open(&self.wal_path) {
            let mut buf = Vec::new();
            if fh.read_to_end(&mut buf).is_ok() && buf.len() >= 4 && &buf[0..4] == WAL_MAGIC {
                let mut pos = 4usize;
                while pos < buf.len() {
                    let Some(len) = read_uvarint(&buf, &mut pos) else {
                        break;
                    };
                    let end = pos.saturating_add(len as usize);
                    if end > buf.len() {
                        break;
                    }
                    let rec = &buf[pos..end];
                    pos = end;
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
                                    interner.register_remote(is_node, id as u16, name);
                                }
                            }
                        }
                        WAL_REC_DEBIT => {
                            if let (
                                Some(ts_ds),
                                Some(origin_id),
                                Some(pool_b),
                                Some(model_id),
                                Some(elapsed_ds),
                                Some(actual_ubp),
                                Some(pred_ubp),
                                Some(tok),
                            ) = (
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
                            ) {
                                debits.push(ColumnarDebitRecord {
                                    ts_ds,
                                    origin_id: origin_id as u16,
                                    pool: PoolCode::from_u8(pool_b),
                                    model_id: model_id as u16,
                                    elapsed_ds: elapsed_ds as u32,
                                    actual_ubp,
                                    pred_ubp,
                                    equiv_out_tokens: tok,
                                });
                            }
                        }
                        WAL_REC_ANCHOR => {
                            if let (
                                Some(ts_ds),
                                Some(pool_b),
                                Some(rem_ubp),
                                Some(w5_ubp),
                                Some(reset_ts),
                                Some(cred_x100),
                                Some(olen),
                            ) = (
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
                                anchors.push(AnchorRecord {
                                    ts_sec: ts_ds as f64 / 10.0,
                                    pool: PoolCode::from_u8(pool_b),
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
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        (debits, anchors)
    }

    /// Compact a set of records into a Zstd Level 15 columnar archive block for the given day tag (e.g. "2026-12-20")
    pub fn write_daily_archive(
        &mut self,
        day_tag: &str,
        records: &[ColumnarDebitRecord],
    ) -> std::io::Result<ArchiveBlockInfo> {
        let compressed = compress_columnar_debits(records, 15)?;
        let fname = format!("{day_tag}.qblk.zst");
        let path = self.archive_dir.join(&fname);
        let tmp = self.archive_dir.join(format!("{fname}.tmp"));
        fs::write(&tmp, &compressed)?;
        fs::rename(&tmp, &path)?;
        self.metrics.wal_bytes_written_session += compressed.len() as u64;
        self.metrics.wal_writes_session += 1;
        let raw_est = (records.len() as u64) * 140;
        let ratio = if compressed.is_empty() {
            1.0
        } else {
            raw_est as f64 / compressed.len() as f64
        };
        let info = ArchiveBlockInfo {
            file_name: fname,
            day_tag: day_tag.to_string(),
            records: records.len(),
            compressed_bytes: compressed.len() as u64,
            raw_json_est_bytes: raw_est,
            ratio,
        };
        self.refresh_archive_inventory();
        Ok(info)
    }

    pub fn refresh_archive_inventory(&mut self) {
        let mut blocks = Vec::new();
        let mut total_comp = 0u64;
        let mut total_raw = 0u64;
        if let Ok(rd) = fs::read_dir(&self.archive_dir) {
            let mut entries: Vec<_> = rd.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for ent in entries {
                let fname = ent.file_name().to_string_lossy().to_string();
                if !fname.ends_with(".qblk.zst") {
                    continue;
                }
                let day_tag = fname.trim_end_matches(".qblk.zst").to_string();
                let comp_bytes = ent.metadata().map(|m| m.len()).unwrap_or(0);
                let records = fs::read(ent.path())
                    .ok()
                    .and_then(|b| decompress_columnar_debits(&b).ok())
                    .map(|v| v.len())
                    .unwrap_or(0);
                let raw_est = (records as u64) * 140;
                let ratio = if comp_bytes > 0 {
                    raw_est as f64 / comp_bytes as f64
                } else {
                    1.0
                };
                total_comp += comp_bytes;
                total_raw += raw_est;
                blocks.push(ArchiveBlockInfo {
                    file_name: fname,
                    day_tag,
                    records,
                    compressed_bytes: comp_bytes,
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
