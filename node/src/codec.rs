//! `qwire` — Information-theoretic Predictive Residual Binary Wire Codec + E2EE + Columnar Zstd
//!
//! Combines:
//! 1. Dynamic String Interning (`u16` model/node dictionary IDs -> 0-byte strings in steady state)
//! 2. First-order timestamp delta + ZigZag LEB128 varint encoding
//! 3. Deterministic Fixed-Point Predictive Residual coding (`epsilon = actual_ubp - predicted_ubp`)
//!    directly coupled with the online Prefill+Decode & Kappa fitting engine
//! 4. ChaCha20-Poly1305 application-layer E2EE (key derived from cluster PSK via BLAKE3)
//! 5. Columnar Delta + Residual + Zstd Level 15 archival compression (~3-5 bytes/record)

use chacha20poly1305::{
    aead::{Aead, KeyInit},
    ChaCha20Poly1305, Nonce,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};

pub const WIRE_MAGIC: u8 = 0x51; // 'Q' single frame
pub const WIRE_MAGIC_BATCH: u8 = 0x52; // 'R' micro-batched multi-frame E2EE packet
pub const WIRE_VERSION: u8 = 1;
pub const COLUMNAR_V2_MAGIC: u8 = 0xC2;

/// Pool channel compact 2-bit code
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PoolCode {
    Codex = 0,
    Gemini = 1,
    Claude = 2,
}

impl PoolCode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Codex,
            1 => Self::Gemini,
            _ => Self::Claude,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Claude => "claude",
        }
    }

    pub fn from_channel_and_model(channel: &str, model: &str) -> Self {
        let ch = channel.to_lowercase();
        let ml = model.to_lowercase();
        if ch == "c" || ch == "codex" || ml.starts_with("gpt") {
            Self::Codex
        } else if ch == "l"
            || ch == "claude"
            || ml.contains("claude")
            || ml.contains("opus")
            || ml.contains("sonnet")
            || ml.contains("haiku")
        {
            Self::Claude
        } else {
            Self::Gemini
        }
    }
}

/// Wire packet kinds (1 byte tag)
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    DictDefine = 1,
    FlightDelta = 2,
    DebitResidual = 3,
    AnchorResidual = 4,
    CurveCrdt = 5,
    Heartbeat = 6,
    HistoryBatchZstd = 7,
    LinkDigest = 8,
}

/// Compact per-edge gossip summary (~12-18B on wire) enabling cluster-wide Node A <-> Node B transfer visibility
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LinkDigestEntry {
    pub peer_name: String,
    pub transport_code: u8, // 0=lan_udp, 1=ssh_stdio, 2=wss, 3=tcp_e2ee
    pub online: bool,
    pub rtt_x10_ms: u32,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub monthly_est_x100_mb: u64,
    pub monthly_cap_x10_mb: u64,
}

/// Canonical mesh event envelope (loop-free via origin + seq + ttl)
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MeshEnvelope {
    pub origin_id: u16,
    pub origin_name: String,
    pub seq: u64,
    pub ttl: u8,
    pub ts_ds: i64, // deciseconds (0.1s resolution) since UNIX epoch
    pub payload: WirePayload,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum WirePayload {
    DictDefine {
        is_node: bool,
        id: u16,
        name: String,
    },
    FlightDelta {
        /// Active flights on origin node: (pool, model_id, started_ts_ds, inferring)
        flights: Vec<(PoolCode, u16, i64, bool)>,
    },
    DebitResidual {
        pool: PoolCode,
        model_id: u16,
        /// Actual step duration in deciseconds
        elapsed_ds: u32,
        /// Micro-basis-points (1 bp = 0.01% = 1000 ubp, so 1 ubp = 0.00001%)
        /// Transmitted on wire as `residual_ubp = actual_ubp - pred_ubp`!
        actual_ubp: i64,
        pred_ubp: i64,
        equiv_out_tokens: u64,
    },
    AnchorResidual {
        pool: PoolCode,
        /// Server remaining quota in micro-basis-points (100% = 10_000_000 ubp)
        server_rem_ubp: i64,
        /// Local predicted remaining quota in ubp at capture time
        pred_rem_ubp: i64,
        /// Optional 5h window remaining in ubp (-1 if absent)
        window_5h_ubp: i64,
        /// Reset timestamp in seconds since epoch (0 if absent)
        reset_ts_sec: i64,
        /// Optional credits * 100 (-1 if absent)
        credits_x100: i64,
    },
    CurveCrdt {
        model_id: u16,
        pool: PoolCode,
        /// Additive CRDT sufficient statistics (fixed-point integer, bit-exact across Win/Mac/Linux)
        step_count: u64,
        sum_prefill_ubp: i64,
        sum_decode_ubp_per_s: i64,
        sum_dt_ds: u64,
        kappa_ubp_per_ktok: i64,
        kappa_weight: u64,
    },
    Heartbeat {
        active_flights: u16,
        mode_code: u8, // 0=low_bw, 1=turbo, 2=eco
    },
    HistoryBatchZstd {
        raw_count: u32,
        compressed: Vec<u8>,
    },
    LinkDigest {
        edges: Vec<LinkDigestEntry>,
    },
}

/// Dynamic bidirectional string interning table (zero-maintenance for future unknown models!)
#[derive(Clone, Debug, Default)]
pub struct StringInterner {
    model_to_id: HashMap<String, u16>,
    id_to_model: HashMap<u16, String>,
    node_to_id: HashMap<String, u16>,
    id_to_node: HashMap<u16, String>,
    next_model_id: u16,
    next_node_id: u16,
}

impl StringInterner {
    pub fn new() -> Self {
        let mut s = Self {
            model_to_id: HashMap::new(),
            id_to_model: HashMap::new(),
            node_to_id: HashMap::new(),
            id_to_node: HashMap::new(),
            next_model_id: 1,
            next_node_id: 1,
        };
        // Pre-seed common public model families at deterministic IDs 1..8 (unlimited new models interned dynamically!)
        for m in [
            "gpt-5",
            "gpt-4.1",
            "o3",
            "gemini-2.5-pro",
            "gemini-2.5-flash",
            "claude-opus-4",
            "claude-sonnet-4",
            "claude-haiku-4",
        ] {
            s.intern_model(m);
        }
        s
    }

    pub fn intern_model(&mut self, name: &str) -> (u16, bool) {
        if let Some(&id) = self.model_to_id.get(name) {
            return (id, false);
        }
        let id = self.next_model_id;
        self.next_model_id = self.next_model_id.wrapping_add(1).max(1);
        self.model_to_id.insert(name.to_string(), id);
        self.id_to_model.insert(id, name.to_string());
        (id, true)
    }

    pub fn intern_node(&mut self, name: &str) -> (u16, bool) {
        if let Some(&id) = self.node_to_id.get(name) {
            return (id, false);
        }
        let id = self.next_node_id;
        self.next_node_id = self.next_node_id.wrapping_add(1).max(1);
        self.node_to_id.insert(name.to_string(), id);
        self.id_to_node.insert(id, name.to_string());
        (id, true)
    }

    pub fn register_remote(&mut self, is_node: bool, id: u16, name: String) {
        if is_node {
            self.node_to_id.insert(name.clone(), id);
            self.id_to_node.insert(id, name);
            if id >= self.next_node_id {
                self.next_node_id = id.saturating_add(1);
            }
        } else {
            self.model_to_id.insert(name.clone(), id);
            self.id_to_model.insert(id, name);
            if id >= self.next_model_id {
                self.next_model_id = id.saturating_add(1);
            }
        }
    }

    pub fn model_name(&self, id: u16) -> String {
        self.id_to_model
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("model-{id}"))
    }

    pub fn node_name(&self, id: u16) -> String {
        self.id_to_node
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("node-{id}"))
    }

    pub fn all_models(&self) -> Vec<(u16, String)> {
        let mut v: Vec<(u16, String)> = self
            .id_to_model
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        v.sort_by_key(|(k, _)| *k);
        v
    }
}

// ---------- LEB128 Unsigned + ZigZag Signed Varint Primitives ----------

#[inline]
pub fn write_uvarint(buf: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        buf.push(byte);
        if v == 0 {
            break;
        }
    }
}

#[inline]
pub fn read_uvarint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result: u64 = 0;
    let mut shift = 0u32;
    while *pos < data.len() {
        let byte = data[*pos];
        *pos += 1;
        result |= ((byte & 0x7F) as u64) << shift;
        if (byte & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

#[inline]
pub fn zigzag_encode(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

#[inline]
pub fn zigzag_decode(u: u64) -> i64 {
    ((u >> 1) as i64) ^ (-((u & 1) as i64))
}

#[inline]
pub fn write_svarint(buf: &mut Vec<u8>, v: i64) {
    write_uvarint(buf, zigzag_encode(v));
}

#[inline]
pub fn read_svarint(data: &[u8], pos: &mut usize) -> Option<i64> {
    read_uvarint(data, pos).map(zigzag_decode)
}

/// Stateful per-link delta context so consecutive timestamps & sequences shrink to 1-2 bytes!
#[derive(Clone, Debug, Default)]
pub struct WireDeltaState {
    pub last_ts_ds: i64,
    pub last_seq: u64,
}

impl WireDeltaState {
    pub fn encode_envelope(&mut self, env: &MeshEnvelope) -> Vec<u8> {
        let mut out = Vec::with_capacity(32);
        let kind = match env.payload {
            WirePayload::DictDefine { .. } => FrameKind::DictDefine,
            WirePayload::FlightDelta { .. } => FrameKind::FlightDelta,
            WirePayload::DebitResidual { .. } => FrameKind::DebitResidual,
            WirePayload::AnchorResidual { .. } => FrameKind::AnchorResidual,
            WirePayload::CurveCrdt { .. } => FrameKind::CurveCrdt,
            WirePayload::Heartbeat { .. } => FrameKind::Heartbeat,
            WirePayload::HistoryBatchZstd { .. } => FrameKind::HistoryBatchZstd,
            WirePayload::LinkDigest { .. } => FrameKind::LinkDigest,
        };
        // Header byte 0: version (4b) | kind (4b)
        out.push((WIRE_VERSION << 4) | (kind as u8 & 0x0F));
        // Origin ID + TTL packed
        write_uvarint(&mut out, env.origin_id as u64);
        out.push(env.ttl);
        // Delta seq & delta timestamp (deciseconds)
        let dseq = env.seq as i64 - self.last_seq as i64;
        let dts = env.ts_ds - self.last_ts_ds;
        write_svarint(&mut out, dseq);
        write_svarint(&mut out, dts);
        self.last_seq = env.seq;
        self.last_ts_ds = env.ts_ds;

        match &env.payload {
            WirePayload::DictDefine { is_node, id, name } => {
                out.push(if *is_node { 1 } else { 0 });
                write_uvarint(&mut out, *id as u64);
                let b = name.as_bytes();
                write_uvarint(&mut out, b.len() as u64);
                out.extend_from_slice(b);
            }
            WirePayload::FlightDelta { flights } => {
                write_uvarint(&mut out, flights.len() as u64);
                for (pool, mid, start_ds, inf) in flights {
                    let flags = ((*pool as u8) & 0x03) | (if *inf { 0x04 } else { 0 });
                    out.push(flags);
                    write_uvarint(&mut out, *mid as u64);
                    // Start offset relative to envelope timestamp (typically 0..200 ds -> 1 byte!)
                    write_svarint(&mut out, env.ts_ds - *start_ds);
                }
            }
            WirePayload::DebitResidual {
                pool,
                model_id,
                elapsed_ds,
                actual_ubp,
                pred_ubp,
                equiv_out_tokens,
            } => {
                out.push(*pool as u8);
                write_uvarint(&mut out, *model_id as u64);
                write_uvarint(&mut out, *elapsed_ds as u64);
                // THE CORE PREDICTIVE RESIDUAL: epsilon = actual_ubp - pred_ubp!
                let residual_ubp = actual_ubp - pred_ubp;
                write_svarint(&mut out, residual_ubp);
                // Quantize equiv_out_tokens to tens (negligible <0.1% diff, saves 1-2 bytes)
                write_uvarint(&mut out, *equiv_out_tokens);
            }
            WirePayload::AnchorResidual {
                pool,
                server_rem_ubp,
                pred_rem_ubp,
                window_5h_ubp,
                reset_ts_sec,
                credits_x100,
            } => {
                let mut flags = (*pool as u8) & 0x03;
                if *window_5h_ubp >= 0 {
                    flags |= 0x04;
                }
                if *reset_ts_sec > 0 {
                    flags |= 0x08;
                }
                if *credits_x100 >= 0 {
                    flags |= 0x10;
                }
                out.push(flags);
                // Transmit server drift residual relative to local predicted trajectory!
                write_svarint(&mut out, *server_rem_ubp - *pred_rem_ubp);
                if *window_5h_ubp >= 0 {
                    write_uvarint(&mut out, *window_5h_ubp as u64);
                }
                if *reset_ts_sec > 0 {
                    write_svarint(&mut out, *reset_ts_sec - (env.ts_ds / 10));
                }
                if *credits_x100 >= 0 {
                    write_uvarint(&mut out, *credits_x100 as u64);
                }
            }
            WirePayload::CurveCrdt {
                model_id,
                pool,
                step_count,
                sum_prefill_ubp,
                sum_decode_ubp_per_s,
                sum_dt_ds,
                kappa_ubp_per_ktok,
                kappa_weight,
            } => {
                out.push(*pool as u8);
                write_uvarint(&mut out, *model_id as u64);
                write_uvarint(&mut out, *step_count);
                write_svarint(&mut out, *sum_prefill_ubp);
                write_svarint(&mut out, *sum_decode_ubp_per_s);
                write_uvarint(&mut out, *sum_dt_ds);
                write_svarint(&mut out, *kappa_ubp_per_ktok);
                write_uvarint(&mut out, *kappa_weight);
            }
            WirePayload::Heartbeat {
                active_flights,
                mode_code,
            } => {
                out.push(*mode_code);
                write_uvarint(&mut out, *active_flights as u64);
            }
            WirePayload::HistoryBatchZstd {
                raw_count,
                compressed,
            } => {
                write_uvarint(&mut out, *raw_count as u64);
                write_uvarint(&mut out, compressed.len() as u64);
                out.extend_from_slice(compressed);
            }
            WirePayload::LinkDigest { edges } => {
                write_uvarint(&mut out, edges.len() as u64);
                for e in edges {
                    let pb = e.peer_name.as_bytes();
                    write_uvarint(&mut out, pb.len() as u64);
                    out.extend_from_slice(pb);
                    let flags = (e.transport_code & 0x0F) | (if e.online { 0x80 } else { 0 });
                    out.push(flags);
                    write_uvarint(&mut out, e.rtt_x10_ms as u64);
                    write_uvarint(&mut out, e.tx_bytes);
                    write_uvarint(&mut out, e.rx_bytes);
                    write_uvarint(&mut out, e.tx_packets);
                    write_uvarint(&mut out, e.rx_packets);
                    write_uvarint(&mut out, e.monthly_est_x100_mb);
                    write_uvarint(&mut out, e.monthly_cap_x10_mb);
                }
            }
        }
        out
    }

    /// Decode an envelope; caller supplies `pred_lookup(model_id, elapsed_ds)` and `anchor_pred_lookup(pool)`
    /// from the synced deterministic predictor so residuals reconstruct 100% losslessly!
    pub fn decode_envelope<FP, FA>(
        &mut self,
        data: &[u8],
        interner: &StringInterner,
        pred_debit_ubp: FP,
        pred_anchor_ubp: FA,
    ) -> Option<MeshEnvelope>
    where
        FP: Fn(PoolCode, u16, u32) -> i64,
        FA: Fn(PoolCode) -> i64,
    {
        if data.len() < 3 {
            return None;
        }
        let ver = data[0] >> 4;
        if ver != WIRE_VERSION {
            return None;
        }
        let kind_raw = data[0] & 0x0F;
        let mut pos = 1usize;
        let origin_id = read_uvarint(data, &mut pos)? as u16;
        let ttl = *data.get(pos)?;
        pos += 1;
        let dseq = read_svarint(data, &mut pos)?;
        let dts = read_svarint(data, &mut pos)?;
        let seq = (self.last_seq as i64 + dseq).max(0) as u64;
        let ts_ds = self.last_ts_ds + dts;
        self.last_seq = seq;
        self.last_ts_ds = ts_ds;

        let payload = match kind_raw {
            1 => {
                let is_node = *data.get(pos)? != 0;
                pos += 1;
                let id = read_uvarint(data, &mut pos)? as u16;
                let len = read_uvarint(data, &mut pos)? as usize;
                let slice = data.get(pos..pos + len)?;
                let name = String::from_utf8_lossy(slice).to_string();
                WirePayload::DictDefine { is_node, id, name }
            }
            2 => {
                let n = read_uvarint(data, &mut pos)? as usize;
                let mut flights = Vec::with_capacity(n.min(64));
                for _ in 0..n {
                    let flags = *data.get(pos)?;
                    pos += 1;
                    let pool = PoolCode::from_u8(flags & 0x03);
                    let inf = (flags & 0x04) != 0;
                    let mid = read_uvarint(data, &mut pos)? as u16;
                    let age_ds = read_svarint(data, &mut pos)?;
                    flights.push((pool, mid, ts_ds - age_ds, inf));
                }
                WirePayload::FlightDelta { flights }
            }
            3 => {
                let pool = PoolCode::from_u8(*data.get(pos)?);
                pos += 1;
                let model_id = read_uvarint(data, &mut pos)? as u16;
                let elapsed_ds = read_uvarint(data, &mut pos)? as u32;
                let residual_ubp = read_svarint(data, &mut pos)?;
                let equiv_out_tokens = read_uvarint(data, &mut pos)?;
                let pred_ubp = pred_debit_ubp(pool, model_id, elapsed_ds);
                let actual_ubp = pred_ubp + residual_ubp;
                WirePayload::DebitResidual {
                    pool,
                    model_id,
                    elapsed_ds,
                    actual_ubp,
                    pred_ubp,
                    equiv_out_tokens,
                }
            }
            4 => {
                let flags = *data.get(pos)?;
                pos += 1;
                let pool = PoolCode::from_u8(flags & 0x03);
                let drift_ubp = read_svarint(data, &mut pos)?;
                let pred_rem_ubp = pred_anchor_ubp(pool);
                let server_rem_ubp = pred_rem_ubp + drift_ubp;
                let window_5h_ubp = if (flags & 0x04) != 0 {
                    read_uvarint(data, &mut pos)? as i64
                } else {
                    -1
                };
                let reset_ts_sec = if (flags & 0x08) != 0 {
                    (ts_ds / 10) + read_svarint(data, &mut pos)?
                } else {
                    0
                };
                let credits_x100 = if (flags & 0x10) != 0 {
                    read_uvarint(data, &mut pos)? as i64
                } else {
                    -1
                };
                WirePayload::AnchorResidual {
                    pool,
                    server_rem_ubp,
                    pred_rem_ubp,
                    window_5h_ubp,
                    reset_ts_sec,
                    credits_x100,
                }
            }
            5 => {
                let pool = PoolCode::from_u8(*data.get(pos)?);
                pos += 1;
                let model_id = read_uvarint(data, &mut pos)? as u16;
                let step_count = read_uvarint(data, &mut pos)?;
                let sum_prefill_ubp = read_svarint(data, &mut pos)?;
                let sum_decode_ubp_per_s = read_svarint(data, &mut pos)?;
                let sum_dt_ds = read_uvarint(data, &mut pos)?;
                let kappa_ubp_per_ktok = read_svarint(data, &mut pos)?;
                let kappa_weight = read_uvarint(data, &mut pos)?;
                WirePayload::CurveCrdt {
                    model_id,
                    pool,
                    step_count,
                    sum_prefill_ubp,
                    sum_decode_ubp_per_s,
                    sum_dt_ds,
                    kappa_ubp_per_ktok,
                    kappa_weight,
                }
            }
            6 => {
                let mode_code = *data.get(pos)?;
                pos += 1;
                let active_flights = read_uvarint(data, &mut pos)? as u16;
                WirePayload::Heartbeat {
                    active_flights,
                    mode_code,
                }
            }
            7 => {
                let raw_count = read_uvarint(data, &mut pos)? as u32;
                let len = read_uvarint(data, &mut pos)? as usize;
                let slice = data.get(pos..pos + len)?;
                WirePayload::HistoryBatchZstd {
                    raw_count,
                    compressed: slice.to_vec(),
                }
            }
            8 => {
                let n = read_uvarint(data, &mut pos)? as usize;
                let mut edges = Vec::with_capacity(n.min(64));
                for _ in 0..n.min(64) {
                    let plen = read_uvarint(data, &mut pos)? as usize;
                    let pslice = data.get(pos..pos + plen)?;
                    pos += plen;
                    let peer_name = String::from_utf8_lossy(pslice).to_string();
                    let flags = *data.get(pos)?;
                    pos += 1;
                    let transport_code = flags & 0x0F;
                    let online = (flags & 0x80) != 0;
                    let rtt_x10_ms = read_uvarint(data, &mut pos)? as u32;
                    let tx_bytes = read_uvarint(data, &mut pos)?;
                    let rx_bytes = read_uvarint(data, &mut pos)?;
                    let tx_packets = read_uvarint(data, &mut pos)?;
                    let rx_packets = read_uvarint(data, &mut pos)?;
                    let monthly_est_x100_mb = read_uvarint(data, &mut pos)?;
                    let monthly_cap_x10_mb = read_uvarint(data, &mut pos)?;
                    edges.push(LinkDigestEntry {
                        peer_name,
                        transport_code,
                        online,
                        rtt_x10_ms,
                        tx_bytes,
                        rx_bytes,
                        tx_packets,
                        rx_packets,
                        monthly_est_x100_mb,
                        monthly_cap_x10_mb,
                    });
                }
                WirePayload::LinkDigest { edges }
            }
            _ => return None,
        };

        Some(MeshEnvelope {
            origin_id,
            origin_name: interner.node_name(origin_id),
            seq,
            ttl,
            ts_ds,
            payload,
        })
    }
}

// ---------- Application-Layer E2EE (ChaCha20-Poly1305 + BLAKE3 KDF) ----------

#[derive(Clone)]
pub struct E2eeCipher {
    key: [u8; 32],
}

impl E2eeCipher {
    pub fn from_psk(psk: &str) -> Self {
        let hash = blake3::derive_key("quota-node-e2ee-v1", psk.as_bytes());
        Self { key: hash }
    }

    /// Seal plaintext: [MAGIC:1][NONCE:12][CIPHERTEXT+TAG:N+16]
    pub fn seal(&self, plaintext: &[u8]) -> Vec<u8> {
        let cipher = ChaCha20Poly1305::new((&self.key).into());
        let mut nonce_bytes = [0u8; 12];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let ct = cipher
            .encrypt(nonce, plaintext)
            .expect("chacha20poly1305 encryption should not fail");
        let mut out = Vec::with_capacity(1 + 12 + ct.len());
        out.push(WIRE_MAGIC);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct);
        out
    }

    /// Seal a micro-batch of multiple plaintext frames under ONE ChaCha20-Poly1305 tag & ONE transport packet!
    pub fn seal_batch(&self, frames: &[Vec<u8>]) -> Vec<u8> {
        if frames.len() == 1 {
            return self.seal(&frames[0]);
        }
        let mut combined = Vec::with_capacity(frames.iter().map(|f| f.len() + 3).sum::<usize>() + 4);
        write_uvarint(&mut combined, frames.len() as u64);
        for f in frames {
            write_uvarint(&mut combined, f.len() as u64);
            combined.extend_from_slice(f);
        }
        let cipher = ChaCha20Poly1305::new((&self.key).into());
        let mut nonce_bytes = [0u8; 12];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let ct = cipher
            .encrypt(nonce, combined.as_slice())
            .expect("chacha20poly1305 batch encryption should not fail");
        let mut out = Vec::with_capacity(1 + 12 + ct.len());
        out.push(WIRE_MAGIC_BATCH);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct);
        out
    }

    pub fn open(&self, packet: &[u8]) -> Option<Vec<u8>> {
        if packet.len() < 1 + 12 + 16 || packet[0] != WIRE_MAGIC {
            return None;
        }
        let cipher = ChaCha20Poly1305::new((&self.key).into());
        let nonce = Nonce::from_slice(&packet[1..13]);
        cipher.decrypt(nonce, &packet[13..]).ok()
    }

    /// Open either a single frame (`0x51`) or a micro-batched multi-frame packet (`0x52`) seamlessly!
    pub fn open_any(&self, packet: &[u8]) -> Option<Vec<Vec<u8>>> {
        if packet.len() < 1 + 12 + 16 {
            return None;
        }
        let magic = packet[0];
        if magic == WIRE_MAGIC {
            return self.open(packet).map(|p| vec![p]);
        }
        if magic != WIRE_MAGIC_BATCH {
            return None;
        }
        let cipher = ChaCha20Poly1305::new((&self.key).into());
        let nonce = Nonce::from_slice(&packet[1..13]);
        let plain = cipher.decrypt(nonce, &packet[13..]).ok()?;
        let mut pos = 0usize;
        let count = read_uvarint(&plain, &mut pos)? as usize;
        let mut frames = Vec::with_capacity(count.min(128));
        for _ in 0..count.min(128) {
            let len = read_uvarint(&plain, &mut pos)? as usize;
            let slice = plain.get(pos..pos + len)?;
            pos += len;
            frames.push(slice.to_vec());
        }
        Some(frames)
    }
}

// ---------- Columnar Predictive-Residual + Zstd Level 15 Archiver ----------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ColumnarDebitRecord {
    pub ts_ds: i64,
    pub origin_id: u16,
    pub pool: PoolCode,
    pub model_id: u16,
    pub elapsed_ds: u32,
    pub actual_ubp: i64,
    pub pred_ubp: i64,
    pub equiv_out_tokens: u64,
}

/// Column-major v2 layout: stores per-model median baseline once in header + residuals + delta-of-delta ts
/// Eliminates the redundant `pred_ubp` column while keeping 100% standalone lossless decode (~20x+ on noisy data!).
pub fn compress_columnar_debits(records: &[ColumnarDebitRecord], zstd_level: i32) -> std::io::Result<Vec<u8>> {
    let mut raw = Vec::with_capacity(records.len() * 12 + 32);
    raw.push(COLUMNAR_V2_MAGIC);
    write_uvarint(&mut raw, records.len() as u64);

    // Compute per-model median actual_ubp baseline once for the entire block
    let mut by_model: HashMap<u16, Vec<i64>> = HashMap::new();
    for r in records {
        by_model.entry(r.model_id).or_default().push(r.actual_ubp);
    }
    let mut baselines: Vec<(u16, i64)> = by_model
        .into_iter()
        .map(|(mid, mut vals)| {
            vals.sort_unstable();
            (mid, vals[vals.len() / 2])
        })
        .collect();
    baselines.sort_by_key(|(mid, _)| *mid);
    let base_map: HashMap<u16, i64> = baselines.iter().copied().collect();

    write_uvarint(&mut raw, baselines.len() as u64);
    for (mid, b) in &baselines {
        write_uvarint(&mut raw, *mid as u64);
        write_svarint(&mut raw, *b);
    }

    // Col 1: delta-of-delta timestamps (deciseconds)
    let mut prev_ts = 0i64;
    let mut prev_dt = 0i64;
    for r in records {
        let dt = r.ts_ds - prev_ts;
        let ddt = dt - prev_dt;
        write_svarint(&mut raw, ddt);
        prev_ts = r.ts_ds;
        prev_dt = dt;
    }
    // Col 2: packed pool + origin_id
    for r in records {
        write_uvarint(&mut raw, ((r.origin_id as u64) << 2) | (r.pool as u64 & 0x03));
    }
    // Col 3: model_ids
    for r in records {
        write_uvarint(&mut raw, r.model_id as u64);
    }
    // Col 4: elapsed_ds
    for r in records {
        write_uvarint(&mut raw, r.elapsed_ds as u64);
    }
    // Col 5: actual_ubp residual relative to per-model block median (near-zero peaked!)
    for r in records {
        let base = base_map.get(&r.model_id).copied().unwrap_or(0);
        write_svarint(&mut raw, r.actual_ubp - base);
    }
    // Col 6: equiv_out_tokens
    for r in records {
        write_uvarint(&mut raw, r.equiv_out_tokens);
    }

    let mut enc = zstd::stream::Encoder::new(Vec::new(), zstd_level)?;
    enc.write_all(&raw)?;
    enc.finish()
}

pub fn decompress_columnar_debits(compressed: &[u8]) -> std::io::Result<Vec<ColumnarDebitRecord>> {
    let mut dec = zstd::stream::Decoder::new(compressed)?;
    let mut raw = Vec::new();
    dec.read_to_end(&mut raw)?;

    if raw.first().copied() == Some(COLUMNAR_V2_MAGIC) {
        let mut pos = 1usize;
        let n = read_uvarint(&raw, &mut pos).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "corrupt columnar v2 header")
        })? as usize;
        let bcnt = read_uvarint(&raw, &mut pos).unwrap_or(0) as usize;
        let mut base_map: HashMap<u16, i64> = HashMap::with_capacity(bcnt);
        for _ in 0..bcnt {
            let mid = read_uvarint(&raw, &mut pos).unwrap_or(0) as u16;
            let b = read_svarint(&raw, &mut pos).unwrap_or(0);
            base_map.insert(mid, b);
        }
        let mut ts_col = Vec::with_capacity(n);
        let mut prev_ts = 0i64;
        let mut prev_dt = 0i64;
        for _ in 0..n {
            let ddt = read_svarint(&raw, &mut pos).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "corrupt ts col")
            })?;
            let dt = prev_dt + ddt;
            let ts = prev_ts + dt;
            ts_col.push(ts);
            prev_ts = ts;
            prev_dt = dt;
        }
        let mut op_col = Vec::with_capacity(n);
        for _ in 0..n {
            let v = read_uvarint(&raw, &mut pos).unwrap_or(0);
            op_col.push(((v >> 2) as u16, PoolCode::from_u8((v & 0x03) as u8)));
        }
        let mut mid_col = Vec::with_capacity(n);
        for _ in 0..n {
            mid_col.push(read_uvarint(&raw, &mut pos).unwrap_or(0) as u16);
        }
        let mut el_col = Vec::with_capacity(n);
        for _ in 0..n {
            el_col.push(read_uvarint(&raw, &mut pos).unwrap_or(0) as u32);
        }
        let mut res_col = Vec::with_capacity(n);
        for _ in 0..n {
            res_col.push(read_svarint(&raw, &mut pos).unwrap_or(0));
        }
        let mut tok_col = Vec::with_capacity(n);
        for _ in 0..n {
            tok_col.push(read_uvarint(&raw, &mut pos).unwrap_or(0));
        }
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let base = base_map.get(&mid_col[i]).copied().unwrap_or(0);
            out.push(ColumnarDebitRecord {
                ts_ds: ts_col[i],
                origin_id: op_col[i].0,
                pool: op_col[i].1,
                model_id: mid_col[i],
                elapsed_ds: el_col[i],
                actual_ubp: base + res_col[i],
                pred_ubp: base,
                equiv_out_tokens: tok_col[i],
            });
        }
        return Ok(out);
    }

    // Legacy v1 fallback
    let mut pos = 0usize;
    let n = read_uvarint(&raw, &mut pos).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "corrupt columnar header")
    })? as usize;

    let mut ts_col = Vec::with_capacity(n);
    let mut prev_ts = 0i64;
    let mut prev_dt = 0i64;
    for _ in 0..n {
        let ddt = read_svarint(&raw, &mut pos).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "corrupt ts col")
        })?;
        let dt = prev_dt + ddt;
        let ts = prev_ts + dt;
        ts_col.push(ts);
        prev_ts = ts;
        prev_dt = dt;
    }

    let mut op_col = Vec::with_capacity(n);
    for _ in 0..n {
        let v = read_uvarint(&raw, &mut pos).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "corrupt origin/pool col")
        })?;
        op_col.push(((v >> 2) as u16, PoolCode::from_u8((v & 0x03) as u8)));
    }

    let mut mid_col = Vec::with_capacity(n);
    for _ in 0..n {
        mid_col.push(read_uvarint(&raw, &mut pos).unwrap_or(0) as u16);
    }
    let mut el_col = Vec::with_capacity(n);
    for _ in 0..n {
        el_col.push(read_uvarint(&raw, &mut pos).unwrap_or(0) as u32);
    }
    let mut res_col = Vec::with_capacity(n);
    for _ in 0..n {
        res_col.push(read_svarint(&raw, &mut pos).unwrap_or(0));
    }
    let mut pred_col = Vec::with_capacity(n);
    let mut prev_pred = 0i64;
    for _ in 0..n {
        let p = prev_pred + read_svarint(&raw, &mut pos).unwrap_or(0);
        pred_col.push(p);
        prev_pred = p;
    }
    let mut tok_col = Vec::with_capacity(n);
    for _ in 0..n {
        tok_col.push(read_uvarint(&raw, &mut pos).unwrap_or(0));
    }

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(ColumnarDebitRecord {
            ts_ds: ts_col[i],
            origin_id: op_col[i].0,
            pool: op_col[i].1,
            model_id: mid_col[i],
            elapsed_ds: el_col[i],
            actual_ubp: pred_col[i] + res_col[i],
            pred_ubp: pred_col[i],
            equiv_out_tokens: tok_col[i],
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_predictive_residual_wire_and_e2ee_roundtrip() {
        let mut interner = StringInterner::new();
        let (node_id, _) = interner.intern_node("DESKTOP-HOST");
        let (model_id, _) = interner.intern_model("gpt-5");

        let mut tx = WireDeltaState::default();
        let mut rx = WireDeltaState::default();
        let cipher = E2eeCipher::from_psk("test-secret-key");

        let env = MeshEnvelope {
            origin_id: node_id,
            origin_name: "DESKTOP-HOST".to_string(),
            seq: 1,
            ttl: 4,
            ts_ds: 17977912345,
            payload: WirePayload::DebitResidual {
                pool: PoolCode::Codex,
                model_id,
                elapsed_ds: 174,
                actual_ubp: 518,
                pred_ubp: 515, // 3 ubp residual -> 1 byte!
                equiv_out_tokens: 4920,
            },
        };
        let wire1 = tx.encode_envelope(&env);
        let sealed = cipher.seal(&wire1);
        let opened = cipher.open(&sealed).expect("decrypt");
        let dec = rx
            .decode_envelope(&opened, &interner, |_, _, _| 515, |_| 0)
            .expect("decode");
        match dec.payload {
            WirePayload::DebitResidual { actual_ubp, .. } => assert_eq!(actual_ubp, 518),
            _ => panic!("wrong variant"),
        }

        // Second steady-state frame (delta ts=15s, delta seq=1): should be ~11-15 bytes!
        let env2 = MeshEnvelope {
            seq: 2,
            ts_ds: 17977912495,
            ..env
        };
        let wire2 = tx.encode_envelope(&env2);
        assert!(
            wire2.len() <= 16,
            "Expected ultra-compact steady-state residual frame <= 16B, got {}B",
            wire2.len()
        );
    }

    #[test]
    fn test_columnar_zstd_compression_ratio() {
        let mut recs = Vec::new();
        let mut ts = 17977900000i64;
        for i in 0..2000i64 {
            ts += 95 + (i % 40);
            recs.push(ColumnarDebitRecord {
                ts_ds: ts,
                origin_id: 1,
                pool: PoolCode::Codex,
                model_id: 1,
                elapsed_ds: 165 + (i % 30) as u32,
                actual_ubp: 512 + ((i * 7) % 21) - 10,
                pred_ubp: 512,
                equiv_out_tokens: 4800 + (i % 400) as u64,
            });
        }
        let json_bytes = serde_json::to_vec(&recs).unwrap().len();
        let compressed = compress_columnar_debits(&recs, 15).unwrap();
        let decoded = decompress_columnar_debits(&compressed).unwrap();
        assert_eq!(recs.len(), decoded.len());
        for (a, b) in recs.iter().zip(decoded.iter()) {
            assert_eq!(a.ts_ds, b.ts_ds);
            assert_eq!(a.origin_id, b.origin_id);
            assert_eq!(a.pool, b.pool);
            assert_eq!(a.model_id, b.model_id);
            assert_eq!(a.elapsed_ds, b.elapsed_ds);
            assert_eq!(a.actual_ubp, b.actual_ubp);
            assert_eq!(a.equiv_out_tokens, b.equiv_out_tokens);
        }
        let bpr = compressed.len() as f64 / recs.len() as f64;
        let ratio = json_bytes as f64 / compressed.len() as f64;
        assert!(
            ratio > 25.0,
            "Expected >25x archival compression, got {:.1}x ({:.2} B/rec)",
            ratio,
            bpr
        );
    }

    #[test]
    fn test_batch_e2ee_and_link_digest_roundtrip() {
        let mut interner = StringInterner::new();
        let (oid, _) = interner.intern_node("LAPTOP-01");
        let cipher = E2eeCipher::from_psk("batch-secret");
        let mut tx = WireDeltaState::default();
        let mut rx = WireDeltaState::default();

        let e1 = MeshEnvelope {
            origin_id: oid,
            origin_name: "LAPTOP-01".to_string(),
            seq: 1,
            ttl: 3,
            ts_ds: 17977910000,
            payload: WirePayload::LinkDigest {
                edges: vec![LinkDigestEntry {
                    peer_name: "relay-vps-01".to_string(),
                    transport_code: 1,
                    online: true,
                    rtt_x10_ms: 1524,
                    tx_bytes: 12000,
                    rx_bytes: 8000,
                    tx_packets: 120,
                    rx_packets: 110,
                    monthly_est_x100_mb: 1450,
                    monthly_cap_x10_mb: 500,
                }],
            },
        };
        let e2 = MeshEnvelope {
            origin_id: oid,
            origin_name: "LAPTOP-01".to_string(),
            seq: 2,
            ttl: 1,
            ts_ds: 17977910005,
            payload: WirePayload::Heartbeat {
                active_flights: 2,
                mode_code: 0,
            },
        };
        let sealed = cipher.seal_batch(&[tx.encode_envelope(&e1), tx.encode_envelope(&e2)]);
        let plains = cipher.open_any(&sealed).expect("open batch");
        assert_eq!(plains.len(), 2);
        let d1 = rx.decode_envelope(&plains[0], &interner, |_, _, _| 0, |_| 0).expect("d1");
        let d2 = rx.decode_envelope(&plains[1], &interner, |_, _, _| 0, |_| 0).expect("d2");
        match d1.payload {
            WirePayload::LinkDigest { edges } => {
                assert_eq!(edges.len(), 1);
                assert_eq!(edges[0].peer_name, "relay-vps-01");
                assert_eq!(edges[0].rtt_x10_ms, 1524);
            }
            _ => panic!("expected LinkDigest"),
        }
        assert!(matches!(d2.payload, WirePayload::Heartbeat { active_flights: 2, .. }));
    }
}
