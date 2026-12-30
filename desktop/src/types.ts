export interface SparkPoint {
  t: number;
  v: number;
}

export type PeerSyncMode = "low_bw" | "realtime" | "eco";
export type AppLang = "zh" | "en";
export type TaskbarVisualTier = "detailed" | "compact" | "stacked" | "mini" | "icon";
export type TaskbarMaxMode = TaskbarVisualTier | "tray";

export type TaskbarVisualStyle = "card" | "text";

export interface UserConfig {
  visualStyle?: TaskbarVisualStyle;
  mode: TaskbarMaxMode;
  placement: "right" | "left_start" | "left_edge" | "auto";
  refreshSec: number;
  material: "solid" | "acrylic";
  peerSyncMode: PeerSyncMode;
  lang?: AppLang;
  openaiName: string;
  googleName: string;
  claudeName?: string;
  modelAliases?: Record<string, string>;
  rev?: number;
}

export interface ModelFlightCount {
  model: string;
  shortName: string;
  count: number;
}

export interface LivePool {
  rem_pct: number | null;
  last_anchor_ts?: number;
  last_anchor_rem_pct?: number | null;
  est_uncertainty_pct?: number | null;
}

export interface QuotaPoolData {
  forecast?: {
    unit: "pct_per_hour" | "credits_per_hour";
    window?: { window_sec?: number; covered_sec?: number; burn_pct?: number; source?: string;
      confidence?: string | number; anchor_count?: number; anchor_age_sec?: number | null;
      pending_pct?: number; exhausts_before_reset?: boolean | null };
    trend?: { method?: string; confidence?: string | number; exhausts_before_reset?: boolean | null };
    gemini_conversion?: { ratio_5h_to_7d: number | null; consistent: boolean; used: boolean } | null;
  } | null;
  rateWindow?: number | null;
  etaWindowHours?: number | null;
  paceWindowRatio?: number | null;
  rateTrend?: number | null;
  etaTrendHours?: number | null;
  paceTrendRatio?: number | null;
  creditsRateWindow?: number | null;
  creditsEtaWindowHours?: number | null;
  creditsPaceWindowRatio?: number | null;
  creditsRateTrend?: number | null;
  creditsEtaTrendHours?: number | null;
  creditsPaceTrendRatio?: number | null;

  id: string;
  label: string;
  shortTag: string;
  bgBase: string;
  bgFill: string;
  edgeColor: string;
  accent: string;
  remPct: number | null;
  lastAnchorTs?: number | null;
  stateRev?: number | null;
  lastAnchorRemPct?: number | null;
  estUncertaintyPct?: number | null;
  subIntPct?: number | null;
  window5hPct?: number | null;
  inFlight?: boolean;
  peerInFlight?: boolean;
  activeCount?: number;
  peerActiveCount?: number;
  activeModel?: string | null;
  activeModels?: ModelFlightCount[];
  calls1h?: number;
  credits?: number | null;
  creditsMode?: boolean;
  creditsRateLive?: number | null;
  creditsRateSustained?: number | null;
  creditsRate1h?: number | null;
  creditsRate6h?: number | null;
  creditsRate24h?: number | null;
  creditsEtaHours?: number | null;
  creditsPaceRatio?: number | null;
  alertTag?: string | null;
  rateLive?: number | null;
  rateSustained?: number | null;
  rateRemote?: number | null;
  ratePeer?: number | null;
  rateCloud?: number | null;
  rate1h?: number | null;
  rate6h?: number | null;
  rate24h?: number | null;
  paceRatio?: number | null;
  etaExhaustHours?: number | null;
  hoursUntilReset?: number | null;
  resetTime?: string | null;
  bpToNextStep?: number | null;
  sparkline: SparkPoint[];
}

export interface AccountCardData {
  id: string;
  name: string;
  activeCount: number;
  activeModel?: string | null;
  activeModels?: ModelFlightCount[];
  calls1h: number;
  calls6h: number;
  credits?: number | null;
  alertTag?: string | null;
  pools: QuotaPoolData[];
}

export interface ActiveFlightBrief {
  flight_id: string;
  project_name: string;
  model: string;
  shortName?: string;
  role: string;
  elapsed_sec: number;
  channel: string;
  peer_id?: string;
}

export interface PeerNodeSummary {
  peerId: string;
  addr: string;
  online: boolean;
  ageSec: number;
  mode: string;
  rxPackets: number;
  rxBytes: number;
  activeFlights: number;
  models: string[];
}

export type NoticeKind = "forecast" | "reset_confirmed" | "banked_credit" | "notice";
export type RadarPool = "codex" | "gemini";

export interface ResetNoticeItem {
  key: string;
  pool: RadarPool | "both" | "unknown";
  kind: NoticeKind;
  verifiedLandedAt?: number | null;
  verifiedCodexAt?: number | null;
  verifiedGeminiAt?: number | null;
  title: string;
  sourceUrl?: string | null;
}

export interface ResetRadarSummary {
  mode: string;
  healthy: boolean;
  stale: boolean;
  unreadCount: number;
  unreadCodex: number;
  unreadGemini: number;
  activeNotices: ResetNoticeItem[];
}

export interface TelemetrySnapshot {
  resetRadar?: ResetRadarSummary;
  transport?: "IPC" | "HTTP" | null;
  source: "live_mem" | "local_file" | "none";
  daemonGen?: number | null;
  t?: number | null;
  forecastSchemaVersion?: number | null;
  paceWindowSec?: number | null;
  fetchedAtMs: number;
  updatedAt?: string | null;
  error?: string | null;
  peerSyncMode?: PeerSyncMode;
  peers?: PeerNodeSummary[];
  accounts: AccountCardData[];
  activeFlights: ActiveFlightBrief[];
}

export interface HistorySeriesPoint {
  t: number;
  kind: string;
  codexSmoothPct?: number | null;
  codexServerPct?: number | null;
  codexCredits?: number | null;
  codexAnchorTs?: number | null;
  codexCreditsTs?: number | null;
  geminiWeeklyPct?: number | null;
  gemini5hPct?: number | null;
  claudeWeeklyPct?: number | null;
}

export interface DebitEventItem {
  ts: string;
  t: number;
  channel: string;
  model: string;
  deltaBp: number;
  equivOutTokens: number;
  elapsedSec: number;
}

export interface BucketDebitEvent {
  t: number;
  pool: "codex" | "gemini" | "claude" | string;
  model: string;
  shortName?: string;
  bp: number;
  dur: number;
  unlinked?: boolean;
}

export interface HistoryBundle {
  t: number;
  hours: number;
  daemonGen?: number | null;
  codexStateRev?: number | null;
  codexCreditsMode?: boolean | null;
  codexCredits?: number | null;
  series: HistorySeriesPoint[];
  recentDebits: DebitEventItem[];
  bucketEvents?: BucketDebitEvent[];
}

export type NodeRole = "probe" | "ui" | "backup" | "relay";
export type LinkTransport = "lan_udp" | "tcp_e2ee" | "wss" | "ssh_stdio";
export type SyncProfile = "turbo" | "low_bw" | "eco";
export type SyncTopic = "flights" | "debits" | "anchors" | "curves";

export type BudgetTier = "normal" | "coalesce" | "throttled" | "hard_cap";

export interface MeshLinkItem {
  id: string;
  peer_name: string;
  transport: LinkTransport;
  endpoint: string;
  remote_cmd?: string | null;
  proxy: string;
  effective_proxy?: string;
  profile: SyncProfile;
  enabled: boolean;
  send_topics: SyncTopic[];
  recv_topics: SyncTopic[];
  relay_forward: boolean;
  monthly_cap_mb: number;
  coalesce_ms: number;
  online?: boolean;
  rtt_ms?: number | null;
  age_sec?: number;
  tx_packets?: number;
  rx_packets?: number;
  tx_wire_bytes?: number;
  rx_wire_bytes?: number;
  monthly_actual_mb?: number;
  monthly_est_mb?: number;
  budget_tier?: BudgetTier;
  effective_coalesce_ms?: number;
  budget_throttled?: boolean;
  active_flights?: number;
  models?: string;
  last_error?: string | null;
}

export interface FittedModelItem {
  model: string;
  short_name: string;
  pool: string;
  status: "prior" | "calibrating" | "mixed" | "verified" | "drifted" | "locked";
  step_count: number;
  prefill_bp: number;
  decode_bps: number;
  mean_dt_sec: number;
  kappa_bp_per_ktok: number;
  kappa_weight: number;
  mae_bp: number;
  residual_samples: number;
  clean_solo_windows?: number;
  mixed_windows?: number;
  oos_windows?: number;
  oos_mae_pct?: number | null;
  oos_rel_err_pct?: number | null;
}

export interface AnchorValidation {
  windows: number;
  total_drop_windows?: number;
  rejected_windows?: number;
  explained_coverage_pct?: number | null;
  mae_pct: number | null;
  bias_pct: number | null;
  rel_err_pct: number | null;
}

export interface ArchiveBlockItem {
  file_name: string;
  day_tag: string;
  min_ts_ds?: number;
  max_ts_ds?: number;
  records: number;
  compressed_bytes: number;
  raw_json_est_bytes: number;
  ratio: number;
}

export interface ClusterEdgeItem {
  src_node: string;
  dst_node: string;
  link_id: string;
  is_local: boolean;
  deletable?: boolean;
  transport: string;
  profile: string;
  online: boolean;
  rtt_ms?: number | null;
  tx_bytes: number;
  rx_bytes: number;
  tx_packets: number;
  rx_packets: number;
  header_pct: number;
  monthly_actual_mb?: number | null;
  monthly_est_mb: number;
  budget_tier?: BudgetTier;
  effective_coalesce_ms?: number | null;
  monthly_cap_mb: number;
  relay_forward: boolean;
}

export interface NodeTelemetryPayload {
  transport: "IPC" | "HTTP";
  t: number;
  uptime_sec: number;
  node: {
    node_id: string;
    display_name: string;
    roles: NodeRole[];
    ipc_endpoint?: string;
    api_bind: string;
    udp_bind: string;
    mesh_ws_bind: string;
    default_proxy: string;
    anchor_lease_sec: number;
    pace_window_sec?: number;
    claude_auto_start_cycle?: boolean;
    version: string;
    os: string;
    arch: string;
    e2ee_cipher: string;
  };
  links: MeshLinkItem[];
  cluster_edges?: ClusterEdgeItem[];
  codec: {
    wire_version: number;
    frames_tx: number;
    frames_rx: number;
    packets_tx?: number;
    packets_rx?: number;
    plain_bytes_tx?: number;
    plain_bytes_rx?: number;
    wire_bytes_tx: number;
    wire_bytes_rx: number;
    json_equiv_bytes: number;
    header_est_bytes: number;
    payload_compression_ratio?: number | null;
    compression_ratio: number | null;
    total_wire_ratio?: number | null;
    avg_plain_bytes?: number | null;
    avg_frame_bytes: number | null;
    dict_models_count: number;
    dedup_dropped: number;
    relayed_frames: number;
    anchor_leases_saved: number;
    residual_hist: number[];
  };
  fitting: {
    models: FittedModelItem[];
    anchor_validation?: Partial<Record<"codex" | "gemini" | "claude", AnchorValidation>>;
    consensus_updates: number;
    dirty_windows_rejected: number;
    watermarks: Record<string, number>;
    cloud_bursts: Array<{ t: number; pool: string; delta_pct: number; duration_sec: number }>;
  };
  storage: {
    wal_path: string;
    wal_size_bytes: number;
    wal_bytes_written_session: number;
    wal_writes_session: number;
    wal_kb_per_hr: number;
    wal_records_buffered: number;
    total_debits_in_ram: number;
    total_anchors_in_ram: number;
    archive_blocks: ArchiveBlockItem[];
    archive_total_compressed_bytes: number;
    archive_total_raw_est_bytes: number;
    archive_compression_ratio?: number | null;
  };
  probe: {
    claude_cycle_ping?: {
      enabled: boolean;
      state: "disabled" | "armed" | "pending" | "running" | "attempted";
      last_attempt_ts: number | null;
      last_model: string | null;
      last_outcome: string | null;
      last_seen_active_reset_ts: number;
    };
    mode: string;
    watched_dirs: string[];
    kernel_fs_events: number;
    bytes_tailed: number;
    official_probes_run: number;
    official_probes_skipped_by_lease: number;
  };
}
