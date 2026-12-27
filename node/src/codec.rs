//! `qwire` — Compact Binary Wire Codec + E2EE + Columnar Zstd v3/v4 Archiver
//!
//! Design guarantees:
//! 1. Per-link dictionary namespaces (`WireDeltaState`) prevent node_id/model_id collisions across independent peers.
//! 2. Authoritative absolute values for anchors & debits guarantee exact decoding on fresh/divergent receivers.
//! 3. Envelope `incarnation` + `seq` support restart-safe deduplication and out-of-order delivery.
//! 4. ChaCha20-Poly1305 E2EE with BLAKE3 KDF + optional micro-batch coalescing (`WIRE_MAGIC_BATCH`).
//! 5. Columnar v3/v4 Zstd archival stores every field losslessly with strict error-checked decoding (no silent zero fills).

use chacha20poly1305::{
    aead::{Aead, KeyInit},
    ChaCha20Poly1305, Nonce,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};

pub const MAX_WIRE_FLIGHTS: usize = 64;
pub const MAX_WIRE_DIGESTS: usize = 64;
pub(crate) const MAX_FRAME_BYTES: usize = 64 * 1024;
pub(crate) const SEALED_FRAME_OVERHEAD: usize = 1 + 12 + 16; // magic, nonce, tag
pub const SEND_BATCH_FRAMES: usize = 128;
pub const WIRE_MAGIC: u8 = 0x51; // 'Q' single frame
pub const WIRE_MAGIC_BATCH: u8 = 0x52; // 'R' micro-batched multi-frame E2EE packet
pub const WIRE_VERSION: u8 = 2; // v2 adds incarnation + authoritative values + per-peer dict namespaces
pub const MAX_ARCHIVE_BLOCK_RECORDS: usize = 250_000;
const COLUMNAR_V5_MAGIC: u8 = 0xC5;
const COLUMNAR_V4_MAGIC: u8 = 0xC4;
pub const COLUMNAR_V3_MAGIC: u8 = 0xC3;

/// Pool channel compact 2-bit code
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PoolCode {
    Codex = 0,
    Gemini = 1,
    Claude = 2,
}

impl PoolCode {
    pub fn from_u8(v: u8) -> Result<Self, &'static str> {
        match v {
            0 => Ok(Self::Codex),
            1 => Ok(Self::Gemini),
            2 => Ok(Self::Claude),
            _ => Err("invalid pool code"),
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
        if ch == "c"
            || ch == "codex"
            || ml == "codex"
            || ml.starts_with("gpt")
            || ml.starts_with("o3")
            || ml.starts_with("o4")
        {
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

/// Wire packet kinds (4-bit tag)
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    DictDefine = 1,
    FlightDelta = 2,
    DebitResidual = 3,
    AnchorResidual = 4,
    CurveCrdt = 5,
    Heartbeat = 6,
    LinkDigest = 8,
}

pub(crate) fn valid_anchor_wire_bounds(
    server_rem_ubp: i64,
    window_5h_ubp: i64,
    credits_x100: i64,
) -> bool {
    const FULL_QUOTA_UBP: i64 = 100 * crate::fitting::UBP_PER_PCT;
    (0..=FULL_QUOTA_UBP).contains(&server_rem_ubp)
        && (-1..=FULL_QUOTA_UBP).contains(&window_5h_ubp)
        && credits_x100 >= -1
}

/// Compact per-edge gossip summary enabling cluster-wide Node A <-> Node B transfer visibility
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

/// Canonical mesh event envelope (loop-free & restart-safe via origin + incarnation + seq + ttl)
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MeshEnvelope {
    pub origin_id: u16,
    pub origin_name: String,
    pub incarnation: u32,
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
        /// Active flights on origin node: (pool, model_id, model_name, started_ts_ds, inferring)
        flights: Vec<(PoolCode, u16, String, i64, bool)>,
    },
    DebitResidual {
        pool: PoolCode,
        model_id: u16,
        model_name: String,
        /// Actual step duration in deciseconds
        elapsed_ds: u32,
        /// Authoritative debit in milli-basis-points (1 bp = 0.01% = 1000 units, 100% = 10_000_000 units)
        actual_ubp: i64,
        /// Sender predicted value (encoded on wire as compact residual `actual_ubp - pred_ubp`)
        pred_ubp: i64,
        prefill_share_permille: u16,
        equiv_out_tokens: u64,
    },
    AnchorResidual {
        pool: PoolCode,
        /// Authoritative absolute remaining quota (100% = 10_000_000 units) — independent of receiver state!
        server_rem_ubp: i64,
        /// Optional 5h window remaining (-1 if absent)
        window_5h_ubp: i64,
        /// Reset timestamp in seconds since epoch (0 if absent)
        reset_ts_sec: i64,
        /// Optional credits * 100 (-1 if absent)
        credits_x100: i64,
    },
    CurveCrdt {
        model_id: u16,
        model_name: String,
        pool: PoolCode,
        step_count: u64,
        sum_prefill_ubp: i64,
        sum_decode_ubp_per_s: i64,
        sum_dt_ds: u64,
        kappa_ubp_per_ktok: i64,
        kappa_weight: u64,
        #[serde(default)]
        calibration_provisional: bool,
    },
    Heartbeat {
        active_flights: u16,
        mode_code: u8, // 0=low_bw, 1=turbo, 2=eco
        echo_seq: u64, // echoed sender seq for strict RTT correlation
    },
    LinkDigest {
        edges: Vec<LinkDigestEntry>,
    },
}

/// Canonical local bidirectional string interning table (used for local WAL/RAM; remote peers use per-link tables!)
#[derive(Clone, Debug)]
pub struct StringInterner {
    model_to_id: HashMap<String, u16>,
    id_to_model: HashMap<u16, String>,
    node_to_id: HashMap<String, u16>,
    id_to_node: HashMap<u16, String>,
    next_model_id: u32,
    next_node_id: u32,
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
            s.intern_model(m).expect("fixed model dictionary");
        }
        s
    }

    pub fn intern_model(&mut self, name: &str) -> std::io::Result<(u16, bool)> {
        self.intern(false, name)
    }

    pub fn intern_node(&mut self, name: &str) -> std::io::Result<(u16, bool)> {
        self.intern(true, name)
    }

    fn intern(&mut self, node: bool, name: &str) -> std::io::Result<(u16, bool)> {
        let (map, next) = if node {
            (&self.node_to_id, self.next_node_id)
        } else {
            (&self.model_to_id, self.next_model_id)
        };
        if let Some(&id) = map.get(name) {
            return Ok((id, false));
        }
        let id = u16::try_from(next).map_err(|_| corrupt("persistent dictionary exhausted"))?;
        self.register_local_wal_dict(node, id, name.to_owned())?;
        Ok((id, true))
    }

    pub fn register_local_wal_dict(
        &mut self,
        node: bool,
        id: u16,
        name: String,
    ) -> std::io::Result<()> {
        let (ids, names, next) = if node {
            (
                &mut self.node_to_id,
                &mut self.id_to_node,
                &mut self.next_node_id,
            )
        } else {
            (
                &mut self.model_to_id,
                &mut self.id_to_model,
                &mut self.next_model_id,
            )
        };
        if id == 0
            || names.get(&id).is_some_and(|v| v != &name)
            || ids.get(&name).is_some_and(|&v| v != id)
        {
            return Err(corrupt("conflicting persistent dictionary entry"));
        }
        ids.insert(name.clone(), id);
        names.insert(id, name);
        *next = (*next).max(u32::from(id) + 1);
        Ok(())
    }

    pub fn model_name(&self, id: u16) -> Option<&str> {
        self.id_to_model.get(&id).map(String::as_str)
    }

    pub fn node_name(&self, id: u16) -> Option<&str> {
        self.id_to_node.get(&id).map(String::as_str)
    }

    pub fn all_models(&self) -> Vec<(u16, String)> {
        let mut out: Vec<_> = self
            .id_to_model
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        out.sort_by_key(|(k, _)| *k);
        out
    }

    pub fn all_nodes(&self) -> Vec<(u16, String)> {
        let mut out: Vec<_> = self
            .id_to_node
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        out.sort_by_key(|(k, _)| *k);
        out
    }
}

// ---------- Compact Varint & ZigZag Primitives ----------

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
        if shift == 63 && byte > 1 {
            return None;
        }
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

/// Stateful per-link delta context + ISOLATED per-peer dictionary namespace!
/// Eliminates node_id=1 and dynamic model_id>=9 cross-machine collisions completely!
#[derive(Clone, Debug)]
pub struct WireDeltaState {
    tx_nodes: HashMap<String, u16>,
    tx_models: HashMap<String, u16>,
    pub last_ts_ds: i64,
    pub last_seq: u64,
    /// Per-peer node ID -> node_name namespace
    pub peer_nodes: HashMap<u16, String>,
    /// Per-peer model ID -> model_name namespace (pre-seeded with the 8 deterministic IDs)
    pub peer_models: HashMap<u16, String>,
}

impl Default for WireDeltaState {
    fn default() -> Self {
        let mut peer_models = HashMap::new();
        for (idx, m) in [
            "gpt-5",
            "gpt-4.1",
            "o3",
            "gemini-2.5-pro",
            "gemini-2.5-flash",
            "claude-opus-4",
            "claude-sonnet-4",
            "claude-haiku-4",
        ]
        .iter()
        .enumerate()
        {
            peer_models.insert((idx + 1) as u16, (*m).to_string());
        }
        Self {
            last_ts_ds: 0,
            last_seq: 0,
            peer_nodes: HashMap::new(),
            tx_nodes: HashMap::new(),
            tx_models: peer_models
                .iter()
                .map(|(&id, name)| (name.clone(), id))
                .collect(),
            peer_models,
        }
    }
}

// Link-local IDs are append-only. A queued frame needs just the two lengths
// and delta baseline to undo the unsent suffix, even for a large dictionary.
#[derive(Clone, Copy)]
pub(crate) struct TxCheckpoint {
    seq: u64,
    ts_ds: i64,
    nodes: usize,
    models: usize,
}

impl WireDeltaState {
    fn tx_checkpoint(&self) -> TxCheckpoint {
        TxCheckpoint {
            seq: self.last_seq,
            ts_ds: self.last_ts_ds,
            nodes: self.tx_nodes.len(),
            models: self.tx_models.len(),
        }
    }

    pub(crate) fn restore_tx(&mut self, saved: TxCheckpoint) {
        self.last_seq = saved.seq;
        self.last_ts_ds = saved.ts_ds;
        self.tx_nodes
            .retain(|_, id| usize::from(*id) <= saved.nodes);
        self.tx_models
            .retain(|_, id| usize::from(*id) <= saved.models);
    }

    pub fn resolve_peer_node(&self, id: u16) -> String {
        self.peer_nodes
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("unknown-peer-node-{id}"))
    }

    // A received numeric ID has no meaning on another connection. Allocate
    // from resolved names and put link-local definitions before the first use.
    pub fn encode_link(&mut self, envs: &[MeshEnvelope]) -> Vec<Vec<u8>> {
        self.encode_stream(envs, usize::MAX)
    }

    pub(crate) fn encode_stream(
        &mut self,
        envs: &[MeshEnvelope],
        max_frame: usize,
    ) -> Vec<Vec<u8>> {
        self.encode_for_link(envs, false, max_frame)
    }

    pub(crate) fn encode_queued(
        &mut self,
        env: &MeshEnvelope,
        max_frame: usize,
        burst_limit: usize,
    ) -> (Vec<Vec<u8>>, Vec<(usize, TxCheckpoint)>) {
        let start = self.tx_checkpoint();
        let frames = self.encode_stream(std::slice::from_ref(env), max_frame);
        let mut checkpoints = Vec::new();
        for (i, frame) in frames.iter().enumerate() {
            if frame.len() <= burst_limit {
                continue;
            }
            let mut saved = start;
            if i > 0 {
                // All earlier frames of this envelope are sequence-zero
                // definitions. The origin is interned before any models.
                let nodes = (self.tx_nodes.len() - start.nodes).min(i);
                saved.nodes += nodes;
                saved.models += i - nodes;
                saved.seq = 0;
                saved.ts_ds = env.ts_ds;
            }
            checkpoints.push((i, saved));
        }
        (frames, checkpoints)
    }

    pub fn encode_datagram(&mut self, env: &MeshEnvelope) -> Vec<Vec<u8>> {
        self.last_ts_ds = 0;
        self.last_seq = 0;
        self.encode_for_link(std::slice::from_ref(env), true, usize::MAX)
    }

    fn encode_for_link(
        &mut self,
        envs: &[MeshEnvelope],
        refresh: bool,
        max_frame: usize,
    ) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        for original in envs {
            if Self::validate_payload(&original.payload).is_err() {
                continue;
            }
            let start = frames.len();
            let baseline = self.tx_checkpoint();
            let mut env = original.clone();
            let mut defs = Vec::new();
            let mut intern = |node: bool, name: &str| -> Option<u16> {
                let map = if node {
                    &mut self.tx_nodes
                } else {
                    &mut self.tx_models
                };
                if let Some(&id) = map.get(name) {
                    if refresh && (node || id > 8) {
                        let announced = defs.iter().any(|p| {
                            matches!(p, WirePayload::DictDefine { is_node, id: other, .. }
                                if *is_node == node && *other == id)
                        });
                        if !announced {
                            defs.push(WirePayload::DictDefine {
                                is_node: node,
                                id,
                                name: name.to_owned(),
                            });
                        }
                    }
                    return Some(id);
                }
                let id = u16::try_from(map.len() + 1).ok()?;
                map.insert(name.to_owned(), id);
                defs.push(WirePayload::DictDefine {
                    is_node: node,
                    id,
                    name: name.to_owned(),
                });
                Some(id)
            };
            let Some(oid) = intern(true, &env.origin_name) else {
                continue;
            };
            env.origin_id = oid;
            let send = match &mut env.payload {
                WirePayload::DictDefine { is_node, name, .. } => {
                    intern(*is_node, name);
                    false
                }
                WirePayload::FlightDelta { flights } => {
                    flights.iter_mut().all(|(_, mid, name, _, _)| {
                        if let Some(id) = intern(false, name) {
                            *mid = id;
                            true
                        } else {
                            false
                        }
                    })
                }
                WirePayload::DebitResidual {
                    model_id,
                    model_name,
                    ..
                }
                | WirePayload::CurveCrdt {
                    model_id,
                    model_name,
                    ..
                } => {
                    if let Some(id) = intern(false, model_name) {
                        *model_id = id;
                        true
                    } else {
                        false
                    }
                }
                _ => true,
            };
            for payload in defs {
                frames.extend(self.encode_envelope(&MeshEnvelope {
                    ttl: 1,
                    seq: 0,
                    payload,
                    ..env.clone()
                }));
            }
            if send {
                frames.extend(self.encode_envelope(&env));
            }
            if frames[start..].iter().any(|f| f.len() > max_frame) {
                // A skipped definition must not consume a link-local ID or
                // advance deltas for a payload the peer cannot decode.
                frames.truncate(start);
                self.restore_tx(baseline);
                eprintln!("[quota-node] skipping envelope exceeding {max_frame}-byte frame limit");
            }
        }
        frames
    }

    fn validate_payload(payload: &WirePayload) -> Result<(), &'static str> {
        match payload {
            WirePayload::AnchorResidual {
                server_rem_ubp,
                window_5h_ubp,
                credits_x100,
                ..
            } if !valid_anchor_wire_bounds(*server_rem_ubp, *window_5h_ubp, *credits_x100) => {
                Err("anchor outside wire bounds")
            }
            WirePayload::FlightDelta { flights } if flights.len() > MAX_WIRE_FLIGHTS => {
                Err("too many flights")
            }
            WirePayload::LinkDigest { edges } if edges.len() > MAX_WIRE_DIGESTS => {
                Err("too many digests")
            }
            _ => Ok(()),
        }
    }

    pub fn encode_envelope(&mut self, env: &MeshEnvelope) -> Result<Vec<u8>, &'static str> {
        Self::validate_payload(&env.payload)?;
        let mut out = Vec::with_capacity(32);
        let kind = match env.payload {
            WirePayload::DictDefine { .. } => FrameKind::DictDefine,
            WirePayload::FlightDelta { .. } => FrameKind::FlightDelta,
            WirePayload::DebitResidual { .. } => FrameKind::DebitResidual,
            WirePayload::AnchorResidual { .. } => FrameKind::AnchorResidual,
            WirePayload::CurveCrdt { .. } => FrameKind::CurveCrdt,
            WirePayload::Heartbeat { .. } => FrameKind::Heartbeat,
            WirePayload::LinkDigest { .. } => FrameKind::LinkDigest,
        };
        out.push((WIRE_VERSION << 4) | (kind as u8 & 0x0F));
        write_uvarint(&mut out, env.origin_id as u64);
        write_uvarint(&mut out, env.incarnation as u64);
        out.push(env.ttl);
        let dseq = i64::try_from(i128::from(env.seq) - i128::from(self.last_seq))
            .map_err(|_| "sequence delta overflow")?;
        // Calibration frontiers start at zero. Reserve negative QWIRE v2
        // curve timestamps for provisional values. Older peers still decode
        // the steps but rank the calibration below any real frontier.
        let wire_ts = match &env.payload {
            WirePayload::CurveCrdt { .. } if env.ts_ds < 0 => {
                return Err("negative calibration frontier")
            }
            WirePayload::CurveCrdt {
                calibration_provisional: true,
                ..
            } => !env.ts_ds,
            _ => env.ts_ds,
        };
        let dts = wire_ts
            .checked_sub(self.last_ts_ds)
            .ok_or("timestamp overflow")?;
        write_svarint(&mut out, dseq);
        write_svarint(&mut out, dts);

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
                for (pool, mid, _mname, start_ds, inf) in flights {
                    let flags = ((*pool as u8) & 0x03) | (if *inf { 0x04 } else { 0 });
                    out.push(flags);
                    write_uvarint(&mut out, *mid as u64);
                    write_svarint(
                        &mut out,
                        env.ts_ds
                            .checked_sub(*start_ds)
                            .ok_or("wire delta overflow")?,
                    );
                }
            }
            WirePayload::DebitResidual {
                pool,
                model_id,
                elapsed_ds,
                actual_ubp,
                pred_ubp,
                prefill_share_permille,
                equiv_out_tokens,
                ..
            } => {
                out.push(*pool as u8);
                write_uvarint(&mut out, *model_id as u64);
                write_uvarint(&mut out, *elapsed_ds as u64);
                // Authoritative actual_ubp + compact prediction residual (independent of receiver fitter!)
                write_svarint(&mut out, *actual_ubp);
                write_svarint(
                    &mut out,
                    actual_ubp
                        .checked_sub(*pred_ubp)
                        .ok_or("wire delta overflow")?,
                );
                write_uvarint(&mut out, *prefill_share_permille as u64);
                write_uvarint(&mut out, *equiv_out_tokens);
            }
            WirePayload::AnchorResidual {
                pool,
                server_rem_ubp,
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
                // Authoritative absolute anchor value — fresh receivers always decode exact percentage!
                write_svarint(&mut out, *server_rem_ubp);
                if *window_5h_ubp >= 0 {
                    write_uvarint(&mut out, *window_5h_ubp as u64);
                }
                if *reset_ts_sec > 0 {
                    write_svarint(
                        &mut out,
                        reset_ts_sec
                            .checked_sub(env.ts_ds / 10)
                            .ok_or("wire delta overflow")?,
                    );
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
                ..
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
                echo_seq,
            } => {
                out.push(*mode_code);
                write_uvarint(&mut out, *active_flights as u64);
                write_uvarint(&mut out, *echo_seq);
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
        self.last_seq = env.seq;
        self.last_ts_ds = wire_ts;
        Ok(out)
    }

    /// Decode an envelope using THIS link's isolated per-peer dictionary namespace.
    /// `DictDefine` updates the peer namespace BEFORE resolving `origin_name`, so fresh nodes never collide on id=1!
    pub fn decode_envelope(&mut self, data: &[u8]) -> Option<MeshEnvelope> {
        if data.len() < 4 {
            return None;
        }
        let ver = data[0] >> 4;
        if ver != WIRE_VERSION {
            return None;
        }
        let kind_raw = data[0] & 0x0F;
        let mut pos = 1usize;
        let origin_id = u16::try_from(read_uvarint(data, &mut pos)?).ok()?;
        let incarnation = u32::try_from(read_uvarint(data, &mut pos)?).ok()?;
        let ttl = *data.get(pos)?;
        pos += 1;
        let dseq = read_svarint(data, &mut pos)?;
        let dts = read_svarint(data, &mut pos)?;
        let seq = self.last_seq.checked_add_signed(dseq)?;
        let ts_ds = self.last_ts_ds.checked_add(dts)?;

        let payload = match kind_raw {
            1 => {
                let is_node = *data.get(pos)? != 0;
                pos += 1;
                let id = u16::try_from(read_uvarint(data, &mut pos)?).ok()?;
                let len = usize::try_from(read_uvarint(data, &mut pos)?).ok()?;
                let end = pos.checked_add(len)?;
                let name = std::str::from_utf8(data.get(pos..end)?).ok()?.to_owned();
                pos = end;
                WirePayload::DictDefine { is_node, id, name }
            }
            2 => {
                let n = usize::try_from(read_uvarint(data, &mut pos)?).ok()?;
                if n > MAX_WIRE_FLIGHTS {
                    return None;
                }
                let mut flights = Vec::with_capacity(n);
                for _ in 0..n {
                    let flags = *data.get(pos)?;
                    pos += 1;
                    let pool = PoolCode::from_u8(flags & 0x03).ok()?;
                    let inf = (flags & 0x04) != 0;
                    let mid = u16::try_from(read_uvarint(data, &mut pos)?).ok()?;
                    let age_ds = read_svarint(data, &mut pos)?;
                    let mname = self.peer_models.get(&mid)?.clone();
                    flights.push((pool, mid, mname, ts_ds.checked_sub(age_ds)?, inf));
                }
                WirePayload::FlightDelta { flights }
            }
            3 => {
                let pool = PoolCode::from_u8(*data.get(pos)?).ok()?;
                pos += 1;
                let model_id = u16::try_from(read_uvarint(data, &mut pos)?).ok()?;
                let elapsed_ds = u32::try_from(read_uvarint(data, &mut pos)?).ok()?;
                let actual_ubp = read_svarint(data, &mut pos)?;
                let residual_ubp = read_svarint(data, &mut pos)?;
                let prefill_share_permille = u16::try_from(read_uvarint(data, &mut pos)?).ok()?;
                if prefill_share_permille > 1000 {
                    return None;
                }
                let equiv_out_tokens = read_uvarint(data, &mut pos)?;
                let pred_ubp = actual_ubp.checked_sub(residual_ubp)?;
                let model_name = self.peer_models.get(&model_id)?.clone();
                WirePayload::DebitResidual {
                    pool,
                    model_id,
                    model_name,
                    elapsed_ds,
                    actual_ubp,
                    pred_ubp,
                    prefill_share_permille,
                    equiv_out_tokens,
                }
            }
            4 => {
                let flags = *data.get(pos)?;
                pos += 1;
                let pool = PoolCode::from_u8(flags & 0x03).ok()?;
                let server_rem_ubp = read_svarint(data, &mut pos)?;
                let window_5h_ubp = if (flags & 0x04) != 0 {
                    i64::try_from(read_uvarint(data, &mut pos)?).ok()?
                } else {
                    -1
                };
                let reset_ts_sec = if (flags & 0x08) != 0 {
                    (ts_ds / 10).checked_add(read_svarint(data, &mut pos)?)?
                } else {
                    0
                };
                let credits_x100 = if (flags & 0x10) != 0 {
                    i64::try_from(read_uvarint(data, &mut pos)?).ok()?
                } else {
                    -1
                };
                if !valid_anchor_wire_bounds(server_rem_ubp, window_5h_ubp, credits_x100) {
                    return None;
                }
                WirePayload::AnchorResidual {
                    pool,
                    server_rem_ubp,
                    window_5h_ubp,
                    reset_ts_sec,
                    credits_x100,
                }
            }
            5 => {
                let calibration_provisional = ts_ds < 0;
                let pool = PoolCode::from_u8(*data.get(pos)?).ok()?;
                pos += 1;
                let model_id = u16::try_from(read_uvarint(data, &mut pos)?).ok()?;
                let step_count = read_uvarint(data, &mut pos)?;
                let sum_prefill_ubp = read_svarint(data, &mut pos)?;
                let sum_decode_ubp_per_s = read_svarint(data, &mut pos)?;
                let sum_dt_ds = read_uvarint(data, &mut pos)?;
                let kappa_ubp_per_ktok = read_svarint(data, &mut pos)?;
                let kappa_weight = read_uvarint(data, &mut pos)?;
                let model_name = self.peer_models.get(&model_id)?.clone();
                WirePayload::CurveCrdt {
                    model_id,
                    model_name,
                    pool,
                    step_count,
                    sum_prefill_ubp,
                    sum_decode_ubp_per_s,
                    sum_dt_ds,
                    kappa_ubp_per_ktok,
                    kappa_weight,
                    calibration_provisional,
                }
            }
            6 => {
                let mode_code = *data.get(pos)?;
                pos += 1;
                let active_flights = u16::try_from(read_uvarint(data, &mut pos)?).ok()?;
                let echo_seq = read_uvarint(data, &mut pos)?;
                WirePayload::Heartbeat {
                    active_flights,
                    mode_code,
                    echo_seq,
                }
            }
            8 => {
                let n = usize::try_from(read_uvarint(data, &mut pos)?).ok()?;
                if n > MAX_WIRE_DIGESTS {
                    return None;
                }
                let mut edges = Vec::with_capacity(n);
                for _ in 0..n {
                    let plen = usize::try_from(read_uvarint(data, &mut pos)?).ok()?;
                    let pslice = data.get(pos..pos.checked_add(plen)?)?;
                    pos += plen;
                    let peer_name = String::from_utf8_lossy(pslice).to_string();
                    let flags = *data.get(pos)?;
                    pos += 1;
                    let transport_code = flags & 0x0F;
                    let online = (flags & 0x80) != 0;
                    let rtt_x10_ms = u32::try_from(read_uvarint(data, &mut pos)?).ok()?;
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

        if pos != data.len() {
            return None;
        }
        if let WirePayload::DictDefine { is_node, id, name } = &payload {
            let map = if *is_node {
                &mut self.peer_nodes
            } else {
                &mut self.peer_models
            };
            map.insert(*id, name.clone());
        }
        self.last_seq = seq;
        // Delta state always follows the encoded timestamp, including its tag.
        self.last_ts_ds = ts_ds;
        let ts_ds = if matches!(
            payload,
            WirePayload::CurveCrdt {
                calibration_provisional: true,
                ..
            }
        ) {
            !ts_ds
        } else {
            ts_ds
        };
        Some(MeshEnvelope {
            origin_id,
            origin_name: self.resolve_peer_node(origin_id),
            incarnation,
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

    #[cfg(test)]
    pub fn seal_link_batches(
        &self,
        tx: &mut WireDeltaState,
        envs: &[MeshEnvelope],
    ) -> Vec<Vec<u8>> {
        tx.encode_link(envs)
            .chunks(SEND_BATCH_FRAMES)
            .map(|chunk| self.seal_batch(chunk))
            .collect()
    }

    pub fn seal_batch(&self, frames: &[Vec<u8>]) -> Vec<u8> {
        if frames.len() == 1 {
            return self.seal(&frames[0]);
        }
        let mut combined =
            Vec::with_capacity(frames.iter().map(|f| f.len() + 3).sum::<usize>() + 4);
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
        if packet.len() < SEALED_FRAME_OVERHEAD || packet[0] != WIRE_MAGIC {
            return None;
        }
        let cipher = ChaCha20Poly1305::new((&self.key).into());
        let nonce = Nonce::from_slice(&packet[1..13]);
        cipher.decrypt(nonce, &packet[13..]).ok()
    }

    pub fn open_any(&self, packet: &[u8]) -> Option<Vec<Vec<u8>>> {
        if packet.len() < SEALED_FRAME_OVERHEAD {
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
        let count = usize::try_from(read_uvarint(&plain, &mut pos)?).ok()?;
        if count > 256 {
            return None;
        }
        let mut frames = Vec::with_capacity(count);
        for _ in 0..count {
            let len = usize::try_from(read_uvarint(&plain, &mut pos)?).ok()?;
            let slice = plain.get(pos..pos.checked_add(len)?)?;
            pos += len;
            frames.push(slice.to_vec());
        }
        if pos != plain.len() {
            return None;
        }
        Some(frames)
    }
}

// ---------- Lossless Columnar v3/v4 + Zstd Level 15 Archiver (Zero Silent Zero-Fills!) ----------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ColumnarDebitRecord {
    /// Original wire identity for local and remote debits. Absent on legacy data.
    pub source_version: Option<(u32, u64)>,
    /// Hops remaining after ingestion. Legacy remote records cannot be forwarded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_ttl: Option<u8>,
    pub event_ordinal: u64,
    pub ts_ds: i64,
    pub origin_id: u16,
    pub pool: PoolCode,
    pub model_id: u16,
    pub elapsed_ds: u32,
    pub actual_ubp: i64,
    pub pred_ubp: i64,
    pub prefill_share_permille: u16,
    pub equiv_out_tokens: u64,
}

fn corrupt(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg)
}

/// Columnar v3/v4/v5 lossless encoder: preserves EVERY field (including event_ordinal, pred_ubp, prefill_share_permille)
/// with per-model median baselines + prediction residuals + delta-of-delta timestamps + Zstd level 15.
pub fn compress_columnar_debits(
    records: &[ColumnarDebitRecord],
    zstd_level: i32,
) -> std::io::Result<Vec<u8>> {
    if records.len() > MAX_ARCHIVE_BLOCK_RECORDS
        || records.iter().any(|r| r.prefill_share_permille > 1000)
    {
        return Err(corrupt("invalid archive size or prefill"));
    }
    let mut raw = Vec::with_capacity(records.len() * 16 + 32);
    let with_ttl = records.iter().any(|r| r.relay_ttl.is_some());
    let versioned = with_ttl || records.iter().any(|r| r.source_version.is_some());
    raw.push(if with_ttl {
        COLUMNAR_V5_MAGIC
    } else if versioned {
        COLUMNAR_V4_MAGIC
    } else {
        COLUMNAR_V3_MAGIC
    });
    write_uvarint(&mut raw, records.len() as u64);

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

    // Col 0: monotonic event_ordinal deltas
    let mut prev_ord = 0i64;
    for r in records {
        let ord = i64::try_from(r.event_ordinal).map_err(|_| corrupt("ordinal overflow"))?;
        if ord <= prev_ord {
            return Err(corrupt("non-increasing ordinal"));
        }
        write_svarint(&mut raw, ord - prev_ord);
        prev_ord = ord;
    }
    // Col 1: delta-of-delta timestamps (deciseconds)
    let mut prev_ts = 0i64;
    let mut prev_dt = 0i64;
    for r in records {
        let dt = r
            .ts_ds
            .checked_sub(prev_ts)
            .ok_or_else(|| corrupt("column overflow"))?;
        write_svarint(
            &mut raw,
            dt.checked_sub(prev_dt)
                .ok_or_else(|| corrupt("column overflow"))?,
        );
        prev_ts = r.ts_ds;
        prev_dt = dt;
    }
    // Col 2: packed pool + origin_id
    for r in records {
        write_uvarint(
            &mut raw,
            ((r.origin_id as u64) << 2) | (r.pool as u64 & 0x03),
        );
    }
    // Col 3: model_ids
    for r in records {
        write_uvarint(&mut raw, r.model_id as u64);
    }
    // Col 4: elapsed_ds
    for r in records {
        write_uvarint(&mut raw, r.elapsed_ds as u64);
    }
    // Col 5: actual_ubp relative to per-model block median
    for r in records {
        let base = base_map[&r.model_id];
        write_svarint(
            &mut raw,
            r.actual_ubp
                .checked_sub(base)
                .ok_or_else(|| corrupt("column overflow"))?,
        );
    }
    // Col 6: exact prediction residual (actual_ubp - pred_ubp) -> preserves pred_ubp 100% losslessly!
    for r in records {
        write_svarint(
            &mut raw,
            r.actual_ubp
                .checked_sub(r.pred_ubp)
                .ok_or_else(|| corrupt("column overflow"))?,
        );
    }
    // Col 7: prefill_share_permille delta
    let mut prev_pf = 720i64;
    for r in records {
        let pf = r.prefill_share_permille as i64;
        write_svarint(&mut raw, pf - prev_pf);
        prev_pf = pf;
    }
    // Col 8: equiv_out_tokens
    for r in records {
        write_uvarint(&mut raw, r.equiv_out_tokens);
    }

    if versioned {
        for r in records {
            if let Some((inc, seq)) = r.source_version {
                write_uvarint(&mut raw, u64::from(inc) + 1);
                write_uvarint(&mut raw, seq);
            } else {
                raw.push(0);
            }
        }
    }
    if with_ttl {
        for r in records {
            write_uvarint(&mut raw, r.relay_ttl.map_or(0, |ttl| u64::from(ttl) + 1));
        }
    }
    let mut enc = zstd::stream::Encoder::new(Vec::new(), zstd_level)?;
    enc.write_all(&raw)?;
    enc.finish()
}

/// Strictly validates every column, pool code, and EOF boundary (zero silent fallback to 0!).
pub fn decompress_columnar_debits(compressed: &[u8]) -> std::io::Result<Vec<ColumnarDebitRecord>> {
    // Even maximal varints and one baseline per record fit within this bound.
    let mut dec =
        zstd::stream::Decoder::new(compressed)?.take((MAX_ARCHIVE_BLOCK_RECORDS * 128 + 32) as u64);
    let mut raw = Vec::new();
    dec.read_to_end(&mut raw)?;

    let with_ttl = raw.first() == Some(&COLUMNAR_V5_MAGIC);
    let versioned = with_ttl || raw.first() == Some(&COLUMNAR_V4_MAGIC);
    if !versioned && raw.first().copied() != Some(COLUMNAR_V3_MAGIC) {
        return Err(corrupt("unsupported or corrupt columnar archive magic"));
    }
    let mut pos = 1usize;
    let n = usize::try_from(
        read_uvarint(&raw, &mut pos).ok_or_else(|| corrupt("missing record count"))?,
    )
    .map_err(|_| corrupt("record count overflow"))?;
    if n > MAX_ARCHIVE_BLOCK_RECORDS {
        return Err(corrupt("archive record count exceeds safety limit"));
    }
    let bcnt = read_uvarint(&raw, &mut pos).ok_or_else(|| corrupt("missing baseline count"))?;
    if bcnt > n as u64 {
        return Err(corrupt("invalid baseline count"));
    }
    let bcnt = bcnt as usize;
    let mut base_map: HashMap<u16, i64> = HashMap::with_capacity(bcnt.min(1024));
    for _ in 0..bcnt {
        let mid = u16::try_from(
            read_uvarint(&raw, &mut pos).ok_or_else(|| corrupt("corrupt baseline mid"))?,
        )
        .map_err(|_| corrupt("column out of range"))?;
        let b = read_svarint(&raw, &mut pos).ok_or_else(|| corrupt("corrupt baseline val"))?;
        if base_map.insert(mid, b).is_some() {
            return Err(corrupt("duplicate baseline"));
        }
    }

    let mut ord_col = Vec::with_capacity(n);
    let mut prev_ord = 0i64;
    for _ in 0..n {
        let d = read_svarint(&raw, &mut pos).ok_or_else(|| corrupt("corrupt ordinal col"))?;
        let o = prev_ord
            .checked_add(d)
            .ok_or_else(|| corrupt("column overflow"))?;
        if o <= prev_ord {
            return Err(corrupt("non-increasing ordinal"));
        }
        ord_col.push(o as u64);
        prev_ord = o;
    }

    let mut ts_col = Vec::with_capacity(n);
    let mut prev_ts = 0i64;
    let mut prev_dt = 0i64;
    for _ in 0..n {
        let ddt = read_svarint(&raw, &mut pos).ok_or_else(|| corrupt("corrupt ts col"))?;
        let dt = prev_dt
            .checked_add(ddt)
            .ok_or_else(|| corrupt("column overflow"))?;
        let ts = prev_ts
            .checked_add(dt)
            .ok_or_else(|| corrupt("column overflow"))?;
        ts_col.push(ts);
        prev_ts = ts;
        prev_dt = dt;
    }

    let mut op_col = Vec::with_capacity(n);
    for _ in 0..n {
        let v = read_uvarint(&raw, &mut pos).ok_or_else(|| corrupt("corrupt origin/pool col"))?;
        let pool = PoolCode::from_u8((v & 0x03) as u8).map_err(corrupt)?;
        op_col.push((
            u16::try_from(v >> 2).map_err(|_| corrupt("origin overflow"))?,
            pool,
        ));
    }

    let mut mid_col = Vec::with_capacity(n);
    for _ in 0..n {
        mid_col.push(
            u16::try_from(
                read_uvarint(&raw, &mut pos).ok_or_else(|| corrupt("corrupt model_id col"))?,
            )
            .map_err(|_| corrupt("column out of range"))?,
        );
    }

    let mut el_col = Vec::with_capacity(n);
    for _ in 0..n {
        el_col.push(
            u32::try_from(
                read_uvarint(&raw, &mut pos).ok_or_else(|| corrupt("corrupt elapsed col"))?,
            )
            .map_err(|_| corrupt("column out of range"))?,
        );
    }

    let mut act_diff_col = Vec::with_capacity(n);
    for _ in 0..n {
        act_diff_col
            .push(read_svarint(&raw, &mut pos).ok_or_else(|| corrupt("corrupt actual col"))?);
    }

    let mut res_col = Vec::with_capacity(n);
    for _ in 0..n {
        res_col.push(read_svarint(&raw, &mut pos).ok_or_else(|| corrupt("corrupt residual col"))?);
    }

    let mut pf_col = Vec::with_capacity(n);
    let mut prev_pf = 720i64;
    for _ in 0..n {
        let d = read_svarint(&raw, &mut pos).ok_or_else(|| corrupt("corrupt prefill col"))?;
        let pf = prev_pf
            .checked_add(d)
            .ok_or_else(|| corrupt("column overflow"))?;
        if !(0..=1000).contains(&pf) {
            return Err(corrupt("invalid prefill"));
        }
        pf_col.push(u16::try_from(pf).map_err(|_| corrupt("invalid prefill"))?);
        prev_pf = pf;
    }

    let mut tok_col = Vec::with_capacity(n);
    for _ in 0..n {
        tok_col.push(read_uvarint(&raw, &mut pos).ok_or_else(|| corrupt("corrupt tokens col"))?);
    }

    let mut versions = vec![None; n];
    if versioned {
        for v in &mut versions {
            let inc = read_uvarint(&raw, &mut pos).ok_or_else(|| corrupt("missing incarnation"))?;
            if inc > 0 {
                *v = Some((
                    u32::try_from(inc - 1).map_err(|_| corrupt("invalid incarnation"))?,
                    read_uvarint(&raw, &mut pos).ok_or_else(|| corrupt("missing sequence"))?,
                ));
            }
        }
    }
    let mut relay_ttls = vec![None; n];
    if with_ttl {
        for ttl in &mut relay_ttls {
            let value = read_uvarint(&raw, &mut pos).ok_or_else(|| corrupt("missing relay TTL"))?;
            if value > 0 {
                *ttl = Some(u8::try_from(value - 1).map_err(|_| corrupt("invalid relay TTL"))?);
            }
        }
    }
    if pos != raw.len() {
        return Err(corrupt("unexpected trailing bytes in columnar archive"));
    }

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let base = *base_map
            .get(&mid_col[i])
            .ok_or_else(|| corrupt("missing model baseline"))?;
        let actual_ubp = base
            .checked_add(act_diff_col[i])
            .ok_or_else(|| corrupt("column overflow"))?;
        let pred_ubp = actual_ubp
            .checked_sub(res_col[i])
            .ok_or_else(|| corrupt("column overflow"))?;
        out.push(ColumnarDebitRecord {
            source_version: versions[i],
            relay_ttl: relay_ttls[i],
            event_ordinal: ord_col[i],
            ts_ds: ts_col[i],
            origin_id: op_col[i].0,
            pool: op_col[i].1,
            model_id: mid_col[i],
            elapsed_ds: el_col[i],
            actual_ubp,
            pred_ubp,
            prefill_share_permille: pf_col[i],
            equiv_out_tokens: tok_col[i],
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flight_pool_recognizes_model_only_codex_and_defaults_to_gemini() {
        for (channel, model, expected) in [
            ("", "CoDeX", PoolCode::Codex),
            ("agy", "GPT-5", PoolCode::Codex),
            ("codex", "opus", PoolCode::Codex),
            ("", "unknown", PoolCode::Gemini),
            ("other", "codex-like", PoolCode::Gemini),
        ] {
            assert_eq!(PoolCode::from_channel_and_model(channel, model), expected);
        }
    }

    #[test]
    fn agy_claude_family_aliases_share_one_pool() {
        for model in ["claude", "Opus", "sonnet", "HAIKU"] {
            assert_eq!(
                PoolCode::from_channel_and_model("agy", model),
                PoolCode::Claude
            );
        }
    }

    #[test]
    fn test_independent_fresh_nodes_decode_exact_anchor_and_dynamic_models() {
        // Simulates P0-05 + P1-01 + P1-02: Node A and fresh Node B both assign themselves origin_id=1
        // and discover completely different 9th models!
        let mut tx_a = WireDeltaState::default();
        let mut rx_b = WireDeltaState::default();
        let cipher = E2eeCipher::from_psk(&crate::config::NodeConfig::default().cluster_psk);

        // 1. Node A announces identity (id=1 -> "NODE-A") and dynamic model (id=9 -> "custom-model-alpha")
        let hs_node = MeshEnvelope {
            origin_id: 1,
            origin_name: "NODE-A".to_string(),
            incarnation: 1001,
            seq: 1,
            ttl: 2,
            ts_ds: 17977910000,
            payload: WirePayload::DictDefine {
                is_node: true,
                id: 1,
                name: "NODE-A".to_string(),
            },
        };
        let hs_model = MeshEnvelope {
            origin_id: 1,
            origin_name: "NODE-A".to_string(),
            incarnation: 1001,
            seq: 2,
            ttl: 2,
            ts_ds: 17977910000,
            payload: WirePayload::DictDefine {
                is_node: false,
                id: 9,
                name: "custom-model-alpha".to_string(),
            },
        };
        // 2. Node A sends first official 80.00% anchor (8_000_000 ubp) to fresh Node B (which has 0 gauge!)
        let anchor_env = MeshEnvelope {
            origin_id: 1,
            origin_name: "NODE-A".to_string(),
            incarnation: 1001,
            seq: 3,
            ttl: 4,
            ts_ds: 17977910010,
            payload: WirePayload::AnchorResidual {
                pool: PoolCode::Codex,
                server_rem_ubp: 8_000_000,
                window_5h_ubp: -1,
                reset_ts_sec: 1797850000,
                credits_x100: -1,
            },
        };
        // 3. Node A sends debit for model_id=9 with actual=518, pred=515
        let debit_env = MeshEnvelope {
            origin_id: 1,
            origin_name: "NODE-A".to_string(),
            incarnation: 1001,
            seq: 4,
            ttl: 4,
            ts_ds: 17977910160,
            payload: WirePayload::DebitResidual {
                pool: PoolCode::Codex,
                model_id: 9,
                model_name: "custom-model-alpha".to_string(),
                elapsed_ds: 174,
                actual_ubp: 518,
                pred_ubp: 515,
                prefill_share_permille: 740,
                equiv_out_tokens: 4920,
            },
        };

        let sealed = cipher.seal_batch(&[
            tx_a.encode_envelope(&hs_node).unwrap(),
            tx_a.encode_envelope(&hs_model).unwrap(),
            tx_a.encode_envelope(&anchor_env).unwrap(),
            tx_a.encode_envelope(&debit_env).unwrap(),
        ]);
        let plains = cipher.open_any(&sealed).expect("decrypt batch");
        assert_eq!(plains.len(), 4);

        let d0 = rx_b.decode_envelope(&plains[0]).expect("d0");
        assert_eq!(d0.origin_name, "NODE-A"); // Must NOT collide with Node B's own id=1!
        let _d1 = rx_b.decode_envelope(&plains[1]).expect("d1");
        let d2 = rx_b.decode_envelope(&plains[2]).expect("d2");
        match d2.payload {
            WirePayload::AnchorResidual { server_rem_ubp, .. } => {
                assert_eq!(
                    server_rem_ubp, 8_000_000,
                    "Fresh receiver must decode exact 80.00% anchor!"
                );
            }
            _ => panic!("expected AnchorResidual"),
        }
        let d3 = rx_b.decode_envelope(&plains[3]).expect("d3");
        match d3.payload {
            WirePayload::DebitResidual {
                model_name,
                actual_ubp,
                pred_ubp,
                prefill_share_permille,
                ..
            } => {
                assert_eq!(model_name, "custom-model-alpha");
                assert_eq!(actual_ubp, 518);
                assert_eq!(pred_ubp, 515);
                assert_eq!(prefill_share_permille, 740);
            }
            _ => panic!("expected DebitResidual"),
        }
    }

    #[test]
    fn test_columnar_v3_lossless_and_corrupt_rejection() {
        let mut recs = Vec::new();
        let mut ts = 17977900000i64;
        for i in 0..500i64 {
            ts += 95 + (i % 40);
            recs.push(ColumnarDebitRecord {
                relay_ttl: None,
                source_version: None,
                event_ordinal: (i + 1) as u64,
                ts_ds: ts,
                origin_id: 1,
                pool: PoolCode::Codex,
                model_id: (1 + (i % 3)) as u16,
                elapsed_ds: 165 + (i % 30) as u32,
                actual_ubp: 512 + ((i * 7) % 21) - 10,
                pred_ubp: 500 + (i % 15),
                prefill_share_permille: (680 + (i % 80)) as u16,
                equiv_out_tokens: 4800 + (i % 400) as u64,
            });
        }
        let compressed = compress_columnar_debits(&recs, 15).unwrap();
        let decoded = decompress_columnar_debits(&compressed).unwrap();
        // EVERY SINGLE FIELD including event_ordinal, pred_ubp, prefill_share_permille must match bit-for-bit!
        assert_eq!(recs, decoded);

        // Truncated/corrupt archive MUST return Err (never substitute 0s!)
        let truncated = &compressed[..compressed.len() / 2];
        assert!(decompress_columnar_debits(truncated).is_err());
    }

    fn versioned_records() -> Vec<ColumnarDebitRecord> {
        [None, Some((0, 1)), Some((u32::MAX, u64::MAX)), None]
            .into_iter()
            .enumerate()
            .map(|(i, source_version)| ColumnarDebitRecord {
                relay_ttl: None,
                event_ordinal: 1 + i as u64,
                source_version,
                ts_ds: 10,
                origin_id: 1,
                model_id: 1,
                pool: PoolCode::Codex,
                elapsed_ds: 20,
                actual_ubp: 10,
                pred_ubp: 12,
                prefill_share_permille: 500,
                equiv_out_tokens: 10,
            })
            .collect()
    }

    #[test]
    fn columnar_v4_mixed_local_remote_and_max_versions() {
        let rows = versioned_records();
        let data = compress_columnar_debits(&rows, 1).unwrap();
        assert_eq!(zstd::decode_all(&data[..]).unwrap()[0], COLUMNAR_V4_MAGIC);
        assert_eq!(decompress_columnar_debits(&data).unwrap(), rows);
    }

    #[test]
    fn r13_02_columnar_v5_preserves_missing_zero_and_maximum_relay_hops() {
        let mut rows = versioned_records();
        rows[1].relay_ttl = Some(0);
        rows[2].relay_ttl = Some(u8::MAX);
        let data = compress_columnar_debits(&rows, 1).unwrap();
        assert_eq!(decompress_columnar_debits(&data).unwrap(), rows);
        let mut raw = zstd::decode_all(&data[..]).unwrap();
        assert_eq!(raw[0], COLUMNAR_V5_MAGIC);
        raw.pop();
        assert!(decompress_columnar_debits(&zstd::encode_all(&raw[..], 1).unwrap()).is_err());
        write_uvarint(&mut raw, 257);
        assert!(decompress_columnar_debits(&zstd::encode_all(&raw[..], 1).unwrap()).is_err());
    }

    #[test]
    fn columnar_v4_rejects_malformed_version_column() {
        let data = compress_columnar_debits(&versioned_records()[1..2], 1).unwrap();
        let mut raw = zstd::decode_all(&data[..]).unwrap();
        assert_eq!(raw.split_off(raw.len() - 2), [1, 1]);
        for fields in [vec![u64::from(u32::MAX) + 2, 1], vec![1], vec![0, 1]] {
            let mut bad = raw.clone();
            for n in fields {
                write_uvarint(&mut bad, n);
            }
            assert!(decompress_columnar_debits(&zstd::encode_all(&bad[..], 1).unwrap()).is_err());
        }
    }

    #[test]
    fn columnar_v4_rejects_truncated_blocks() {
        let data = compress_columnar_debits(&versioned_records(), 1).unwrap();
        let raw = zstd::decode_all(&data[..]).unwrap();
        for end in 0..raw.len() {
            assert!(
                decompress_columnar_debits(&zstd::encode_all(&raw[..end], 1).unwrap()).is_err()
            );
        }
        assert!(decompress_columnar_debits(&data[..data.len() - 1]).is_err());
    }

    #[test]
    fn malformed_columns_never_narrow_clamp_or_default() {
        let check = |fields: &[u64]| {
            let mut raw = vec![COLUMNAR_V3_MAGIC];
            for &v in fields {
                write_uvarint(&mut raw, v);
            }
            let compressed = zstd::encode_all(&raw[..], 1).unwrap();
            decompress_columnar_debits(&compressed)
        };
        let good = [1, 1, 1, 0, 2, 0, 4, 1, 20, 0, 0, 0, 1];
        assert!(check(&good).is_ok());
        for (i, value) in [
            (2, 65536),
            (6, 65536 << 2),
            (7, 65536),
            (7, 2),
            (8, 1 << 32),
            (11, 562),
            (11, 1441),
        ] {
            let mut fields = good;
            fields[i] = value;
            assert_eq!(
                check(&fields).unwrap_err().kind(),
                std::io::ErrorKind::InvalidData
            );
        }
        assert!(check(&[MAX_ARCHIVE_BLOCK_RECORDS as u64 + 1, 0]).is_err());
    }

    #[test]
    fn flight_and_digest_limits_are_symmetric_and_trailing_bytes_are_rejected() {
        for flights in [true, false] {
            for n in [63, 64, 65] {
                let payload = if flights {
                    WirePayload::FlightDelta {
                        flights: vec![(PoolCode::Codex, 1, "gpt-5".into(), 0, true); n],
                    }
                } else {
                    WirePayload::LinkDigest {
                        edges: vec![
                            LinkDigestEntry {
                                peer_name: "example".into(),
                                transport_code: 1,
                                online: true,
                                rtt_x10_ms: 1,
                                tx_bytes: 1,
                                rx_bytes: 2,
                                tx_packets: 3,
                                rx_packets: 4,
                                monthly_est_x100_mb: 5,
                                monthly_cap_x10_mb: 6
                            };
                            n
                        ],
                    }
                };
                let mut env = crate::regression::envelope(1, payload);
                env.ts_ds = 0;
                let mut tx = WireDeltaState::default();
                let bytes = tx.encode_envelope(&env);
                if n == 65 {
                    assert!(bytes.is_err());
                    assert_eq!(tx.last_seq, 0);
                    continue;
                }
                let mut bytes = bytes.unwrap();
                let mut rx = WireDeltaState::default();
                let msg = rx.decode_envelope(&bytes).unwrap();
                match msg.payload {
                    WirePayload::FlightDelta { flights } => assert_eq!(flights.len(), n),
                    WirePayload::LinkDigest { edges } => assert_eq!(edges.len(), n),
                    _ => unreachable!(),
                }
                let mut rx = WireDeltaState::default();
                bytes.push(0);
                assert!(rx.decode_envelope(&bytes).is_none());
                assert_eq!(rx.last_seq, 0);
                bytes.pop();
                // All header fields here fit one byte. Claim 65 with only 64 present.
                assert_eq!(bytes[6], n as u8);
                bytes[6] = 65;
                assert!(rx.decode_envelope(&bytes).is_none());
            }
        }
    }

    #[test]
    fn r27_06_anchor_decoder_enforces_quota_bounds() {
        let full = 100 * crate::fitting::UBP_PER_PCT;
        // Build legacy bytes directly so the encoder can't mask a decoder regression.
        let decode = |server_rem_ubp, window_5h_ubp: Option<u64>| {
            let mut bytes = vec![
                (WIRE_VERSION << 4) | FrameKind::AnchorResidual as u8,
                1,
                1,
                3,
                2,
                0, // origin, incarnation, TTL, sequence and time deltas
                PoolCode::Gemini as u8 | if window_5h_ubp.is_some() { 0x04 } else { 0 },
            ];
            write_svarint(&mut bytes, server_rem_ubp);
            if let Some(window) = window_5h_ubp {
                write_uvarint(&mut bytes, window);
            }
            WireDeltaState::default().decode_envelope(&bytes)
        };
        for rem in [i64::MIN, -1, full + 1, i64::MAX] {
            assert!(decode(rem, None).is_none());
        }
        for window in [full as u64 + 1, i64::MAX as u64, u64::MAX] {
            assert!(decode(full, Some(window)).is_none());
        }
        assert!(decode(full, Some(0)).is_some());
        assert!(decode(0, None).is_some());
    }

    #[test]
    fn r28_04_anchor_encoder_enforces_wire_bounds_before_link_definitions() {
        let full = 100 * crate::fitting::UBP_PER_PCT;
        let anchor = |server_rem_ubp, window_5h_ubp, credits_x100| {
            crate::regression::envelope(
                1,
                WirePayload::AnchorResidual {
                    pool: PoolCode::Gemini,
                    server_rem_ubp,
                    window_5h_ubp,
                    reset_ts_sec: 0,
                    credits_x100,
                },
            )
        };
        for env in [
            anchor(-1, -1, -1),
            anchor(full + 1, 0, 0),
            anchor(full, -2, 0),
            anchor(full, full + 1, 0),
            anchor(full, -1, -2),
        ] {
            let mut tx = WireDeltaState::default();
            assert!(tx.encode_envelope(&env).is_err());
            assert!(tx.encode_datagram(&env).is_empty());
        }
        for (rem, window, credits) in [(0, -1, -1), (0, full, 0), (full, 0, i64::MAX)] {
            let bytes = WireDeltaState::default()
                .encode_envelope(&anchor(rem, window, credits))
                .unwrap();
            assert!(matches!(
                WireDeltaState::default().decode_envelope(&bytes).unwrap().payload,
                WirePayload::AnchorResidual { server_rem_ubp, window_5h_ubp, credits_x100, .. }
                    if (server_rem_ubp, window_5h_ubp, credits_x100) == (rem, window, credits)
            ));
        }
    }

    #[test]
    fn curve_round_trips_full_kappa_ceiling() {
        let env = crate::regression::envelope(
            1,
            WirePayload::CurveCrdt {
                model_id: 1,
                model_name: "claude-opus".into(),
                pool: PoolCode::Claude,
                step_count: 1,
                sum_prefill_ubp: 8000,
                sum_decode_ubp_per_s: 450,
                sum_dt_ds: 600,
                kappa_ubp_per_ktok: 20_000,
                kappa_weight: 2,
                calibration_provisional: false,
            },
        );
        let bytes = WireDeltaState::default().encode_envelope(&env).unwrap();
        let decoded = WireDeltaState::default().decode_envelope(&bytes).unwrap();
        assert!(matches!(
            decoded.payload,
            WirePayload::CurveCrdt {
                kappa_ubp_per_ktok: 20_000,
                ..
            }
        ));
    }

    #[test]
    fn provisional_curve_preserves_v2_layout_and_following_delta() {
        let mut tx = WireDeltaState::default();
        let mut rx = WireDeltaState::default();
        for (seq, ts, provisional) in [(1, 0, true), (2, 10600, true), (3, 10600, false)] {
            let mut env = crate::regression::envelope(
                seq,
                WirePayload::CurveCrdt {
                    model_id: 1,
                    model_name: "gpt-5".into(),
                    pool: PoolCode::Codex,
                    step_count: 1,
                    sum_prefill_ubp: 700,
                    sum_decode_ubp_per_s: 30,
                    sum_dt_ds: 100,
                    kappa_ubp_per_ktok: 132,
                    kappa_weight: 2,
                    calibration_provisional: provisional,
                },
            );
            env.ts_ds = ts;
            let previous = tx.last_ts_ds;
            let bytes = tx.encode_envelope(&env).unwrap();
            // Read the original v2 fields independently of the new decoder.
            let mut pos = 1;
            assert_eq!(read_uvarint(&bytes, &mut pos), Some(env.origin_id.into()));
            assert_eq!(read_uvarint(&bytes, &mut pos), Some(env.incarnation.into()));
            pos += 1; // TTL
            assert_eq!(read_svarint(&bytes, &mut pos), Some(1));
            let raw = previous + read_svarint(&bytes, &mut pos).unwrap();
            assert_eq!(raw, if provisional { -ts - 1 } else { ts });
            assert_eq!(&bytes[pos..], &[0, 1, 1, 0xf8, 10, 60, 100, 0x88, 2, 2]);
            let decoded = rx.decode_envelope(&bytes).unwrap();
            assert_eq!(decoded.ts_ds, ts);
            assert!(
                matches!(decoded.payload, WirePayload::CurveCrdt {calibration_provisional, ..} if calibration_provisional == provisional)
            );
        }
    }

    #[test]
    fn extreme_wire_deltas_fail_without_advancing_state() {
        let mut tx = WireDeltaState::default();
        let mut e = crate::regression::envelope(
            1,
            WirePayload::Heartbeat {
                active_flights: 0,
                mode_code: 0,
                echo_seq: 0,
            },
        );
        e.ts_ds = i64::MIN;
        let first = tx.encode_envelope(&e).unwrap();
        e.ts_ds = i64::MAX;
        assert!(tx.encode_envelope(&e).is_err());
        assert_eq!(tx.last_ts_ds, i64::MIN);
        e.seq = u64::MAX;
        e.ts_ds = 0;
        assert!(tx.encode_envelope(&e).is_err());
        let mut rx = WireDeltaState::default();
        assert!(rx.decode_envelope(&first).is_some());
        assert!(rx.decode_envelope(&first).is_none());
    }
}
