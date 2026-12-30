import type { AppLang, LinkTransport, NodeRole, SyncProfile, SyncTopic } from "./types";

export function resolveLang(lang?: string): AppLang {
  return lang === "en" ? "en" : "zh";
}

export interface I18nDict {
  // Common / Status
  classicCard: string;
  ecoText: string;
  forecast: string;
  reset_confirmed: string;
  banked_credit: string;
  notice: string;
  verified: string;
  markRead: string;
  openSource: string;
  brand: string;
  offline: string;
  idle: string;
  syncing: string;
  save: string;
  set: string;
  apply: string;
  delete: string;
  all: string;
  online: string;
  glass: string;
  solid: string;
  detailed: string;
  compact: string;
  stacked: string;
  mini: string;
  iconOnly: string;
  trayOnly: string;
  maxBarState: string;
  maxBarHint: string;
  hideToTray: string;
  restoreBar: string;
  callsUnit: string;
  shortWindow5h: string;
  connectingBus: string;
  pendingCheckout: string;
  // Taskbar / Flyout
  clickToExpand: string;
  dashboard: string;
  placement: string;
  placeRight: string;
  placeLeftStart: string;
  placeLeftEdge: string;
  placeAuto: string;
  refreshTick: string;
  paceWindowLabel: string;
  paceWindowHint: string;
  trendLabel: string;
  windowLabel: string;
  peerProtocol: string;
  modeLowBw: string;
  modeRealtime: string;
  modeEco: string;
  linkedPeers: string;
  pktsUnit: string;
  language: string;
  localLabel: string;
  remoteLabel: string;
  serverShort: string;
  paceLabel: string;
  paceSafe: string;
  paceEtaPrefix: string;
  paceEtaSuffix: string;
  resetInactive: string;
  resetDaysHours: (d: number, h: number) => string;
  resetHoursMins: (h: number, m: number) => string;
  resetMins: (m: number) => string;
  activeThreads: string;
  noActiveThreads: string;
  chartAndLedger: string;
  // Dashboard Nav Tabs (3 cohesive views)
  tabQuota: string;
  tabMesh: string;
  tabEngine: string;
  // Transfer & Compression additions
  payloadRatio: string;
  wireWithHdr: string;
  archiveRatio: string;
  interNodeTransfer: string;
  colRoute: string;
  colTxRx: string;
  colHdrPct: string;
  medianErr: string;
  focusNode: string;
  allNodes: string;
  ipcZeroPort: string;
  batchPkts: string;
  // Legacy keys kept for compat
  tabTopology: string;
  tabCodec: string;
  tabModels: string;
  tabStorage: string;
  // Quota Tab
  trajectory: string;
  flights: string;
  debitLedger: string;
  colTime: string;
  colPool: string;
  colModel: string;
  colDeltaPct: string;
  colEout: string;
  colDuration: string;
  // Chart
  seriesCodex: string;
  seriesCodexStep: string;
  seriesGemini: string;
  seriesGemini5h: string;
  seriesClaude: string;
  yAxisAuto: string;
  yAxisFull: string;
  noChartData: string;
  creditsAxis: string;
  weeklyAxis: string;
  weeklyExhausted: string;
  creditsBurnLabel: string;
  exhaustedLabel: string;
  // Topology Tab
  meshTopology: string;
  nodeMatrix: string;
  rolesLabel: string;
  defaultProxy: string;
  anchorLeaseSec: string;
  claudeAutoStart: string;
  cyclePing: Record<"on" | "off" | "disabled" | "armed" | "pending" | "running" | "attempted" | "failed" | "interrupted", string>;
  linksLabel: string;
  addLink: string;
  noLinks: string;
  selfTag: string;
  relayTag: string;
  relayForward: string;
  colNode: string;
  colTransport: string;
  colEndpoint: string;
  colProxy: string;
  colProfile: string;
  colRtt: string;
  colTopics: string;
  colEstCap: string;
  colAction: string;
  phPeerName: string;
  phEndpoint: string;
  phProxy: string;
  phCapMb: string;
  phSshCmd: string;
  // Codec & Bandwidth Tab
  wireCompression: string;
  avgFrame: string;
  meshRouting: string;
  e2eeEnvelope: string;
  dictCount: string;
  dedupLabel: string;
  leaseSaved: string;
  predictiveResidual: string;
  fixedPointSync: string;
  monthlyBudget: string;
  actualMtd: string;
  projected: string;
  budgetCoalesce: string;
  budgetThrottled: string;
  budgetHardCap: string;
  headerInclusive: string;
  noBudgetLinks: string;
  // Models Tab
  stepBurnCurve: string;
  autoModels: string;
  crdtUpdates: string;
  dirtyGates: string;
  colTag: string;
  colState: string;
  colPrefill: string;
  colDecode: string;
  colKappa: string;
  colSamples: string;
  stateLocked: string;
  stateCalibrating: string;
  statePrior: string;
  stateMixed: string;
  stateVerified: string;
  stateDrifted: string;
  anchorValidation: string;
  oosMae: string;
  relativeError: string;
  anchorBias: string;
  calibrationWindows: string;
  soloMixed: string;
  explainedCoverage: string;
  rejectedTotal: string;
  enduranceLabel: string;
  trimConcurrency: string;
  headroomLabel: string;
  unlinkedBurn: string;
  peerBurn: string;
  meanDt: string;
  // Storage & IO Tab
  walWriteRate: string;
  kernelFsEvents: string;
  anchorLease: string;
  walRamState: string;
  sessionLabel: string;
  opsLabel: string;
  tailedLabel: string;
  zeroPoll: string;
  skippedLabel: string;
  zstdArchives: string;
  compactNow: string;
  compacting: string;
  noArchives: string;
  colBlock: string;
  colRecs: string;
  colRawEst: string;
  colZstd: string;
  colRatio: string;
  kernelWatchers: string;
  appendOnly: string;
  waitingNodeEngine: string;
  // Enum Maps
  roleName: Record<NodeRole, string>;
  topicName: Record<SyncTopic, string>;
  transportName: Record<LinkTransport, string>;
  profileName: Record<SyncProfile, string>;
}

const ZH: I18nDict = {
  brand: "QUOTA·NODE",
  classicCard: "经典卡片",
  ecoText: "纯文字省电风 (T3)",
  forecast: "⚡预告",
  reset_confirmed: "↻已重置",
  banked_credit: "🎁已存额度",
  notice: "ⓘ通知",
  verified: "✅已实测到账",
  markRead: "标记已读",
  openSource: "打开原文",
  offline: "离线",
  idle: "空闲",
  syncing: "同步中",
  save: "保存",
  set: "应用",
  apply: "应用",
  delete: "删除",
  all: "全部",
  online: "在线",
  glass: "磨砂",
  solid: "实色",
  detailed: "3行详尽",
  compact: "2行极简",
  stacked: "3行叠条",
  mini: "迷你细条",
  iconOnly: "迷你图标",
  trayOnly: "仅托盘",
  maxBarState: "底栏最大状态",
  maxBarHint: "任务栏变窄时自动逐级压缩；仅托盘彻底隐藏底栏",
  hideToTray: "隐藏底栏（仅托盘）",
  restoreBar: "恢复底栏显示",
  callsUnit: "次",
  shortWindow5h: "5h短窗",
  connectingBus: "连接遥测总线…",
  pendingCheckout: "待结账···",
  clickToExpand: "点击向上展开详情面板",
  dashboard: "仪表盘",
  placement: "位置",
  placeRight: "右侧",
  placeLeftStart: "左靠开始",
  placeLeftEdge: "最左端",
  placeAuto: "自动",
  refreshTick: "周期",
  paceWindowLabel: "消耗预测窗口 (秒)",
  trendLabel: "长期趋势",
  windowLabel: "窗口预测",
  paceWindowHint: "影响全部泳道实线、续航和配速。长期虚线独立计算 (30–86400s)",
  peerProtocol: "联动协议",
  modeLowBw: "低流量",
  modeRealtime: "极速",
  modeEco: "超省流",
  linkedPeers: "已联动",
  pktsUnit: "包",
  language: "语言",
  localLabel: "本机",
  remoteLabel: "云/他机",
  serverShort: "表显",
  paceLabel: "配速",
  paceSafe: "稳",
  paceEtaPrefix: "约",
  paceEtaSuffix: "h尽",
  resetInactive: "未激活",
  resetDaysHours: (d, h) => `${d}天 ${h}小时`,
  resetHoursMins: (h, m) => `${h}小时 ${m}分`,
  resetMins: (m) => `${m}分钟`,
  activeThreads: "在途线程",
  noActiveThreads: "当前空闲",
  chartAndLedger: "仪表盘 →",
  tabQuota: "额度",
  tabMesh: "网络 · 传输",
  tabEngine: "引擎 · 存储",
  payloadRatio: "发包净荷压缩",
  wireWithHdr: "含头实测",
  archiveRatio: "本地归档压缩",
  interNodeTransfer: "节点间传输",
  colRoute: "节点对",
  colTxRx: "发 / 收",
  colHdrPct: "包头占比",
  medianErr: "步耗残差 MAE",
  focusNode: "聚焦节点",
  allNodes: "全网",
  ipcZeroPort: "IPC · 零端口",
  batchPkts: "合批包",
  tabTopology: "节点拓扑",
  tabCodec: "压缩 · 流量",
  tabModels: "模型拟合",
  tabStorage: "存储 · IO",
  trajectory: "走势轨迹",
  flights: "在途线程",
  debitLedger: "扣减流水",
  colTime: "时间",
  colPool: "池",
  colModel: "模型",
  colDeltaPct: "扣减",
  colEout: "等效Token",
  colDuration: "耗时",
  seriesCodex: "GPT 平滑",
  seriesCodexStep: "GPT 表显",
  seriesGemini: "Gemini 周池",
  seriesGemini5h: "Gemini 5h",
  seriesClaude: "Claude 周池",
  yAxisAuto: "Y轴：自适应",
  yAxisFull: "Y轴：全量程",
  noChartData: "暂无足够历史点",
  creditsAxis: "余额轴 · cr",
  weeklyAxis: "周额轴 · %",
  weeklyExhausted: "周额 0%",
  creditsBurnLabel: "余额速率",
  exhaustedLabel: "已耗尽",
  meshTopology: "网格拓扑",
  nodeMatrix: "本机矩阵",
  rolesLabel: "节点角色",
  defaultProxy: "默认代理",
  anchorLeaseSec: "锚点租约 (秒)",
  claudeAutoStart: "Claude 100% 唤醒周期",
  cyclePing: {
    on: "开", off: "关", disabled: "已禁用", armed: "待命",
    pending: "等待中", running: "运行中", attempted: "已执行", failed: "失败", interrupted: "中断",
  },
  linksLabel: "链路矩阵",
  addLink: "新增链路",
  noLinks: "暂无链路",
  selfTag: "本机",
  relayTag: "中继",
  relayForward: "允许中继转发",
  colNode: "节点",
  colTransport: "传输",
  colEndpoint: "目标地址",
  colProxy: "代理",
  colProfile: "档位",
  colRtt: "延迟",
  colTopics: "主题",
  colEstCap: "本月已用 · 预计 / 上限",
  colAction: "操作",
  phPeerName: "节点名称",
  phEndpoint: "主机 / IP:端口 / WSS",
  phProxy: "代理 (system|direct|socks5://...)",
  phCapMb: "月上限 MB",
  phSshCmd: "SSH 远端命令 (可选)",
  wireCompression: "线缆压缩比",
  avgFrame: "平均帧长",
  meshRouting: "中继转发",
  e2eeEnvelope: "端到端加密",
  dictCount: "字典",
  dedupLabel: "去重",
  leaseSaved: "租约省查",
  predictiveResidual: "预测残差 |ε| (bp)",
  fixedPointSync: "定点同步",
  monthlyBudget: "月流量看门狗",
  actualMtd: "本月已用",
  projected: "预计全月",
  budgetCoalesce: "合并发送",
  budgetThrottled: "限流",
  budgetHardCap: "硬上限",
  headerInclusive: "含 L3/L4 包头",
  noBudgetLinks: "暂无链路预算",
  stepBurnCurve: "步内消耗曲线",
  autoModels: "自动发现模型",
  crdtUpdates: "共识更新",
  dirtyGates: "脏窗拦截",
  colTag: "短名",
  colState: "状态",
  colPrefill: "Prefill",
  colDecode: "Decode/s",
  colKappa: "κ (bp/k)",
  colSamples: "样本",
  stateLocked: "已锁定",
  stateCalibrating: "校准中",
  statePrior: "先验",
  stateMixed: "混合",
  stateVerified: "已验证",
  stateDrifted: "已漂移",
  anchorValidation: "官方锚点验证",
  oosMae: "样本外 MAE",
  relativeError: "相对误差",
  anchorBias: "偏差",
  calibrationWindows: "校准窗",
  soloMixed: "单模型主导 / 混合",
  explainedCoverage: "解释率",
  rejectedTotal: "拒收 / 总降窗",
  enduranceLabel: "续航",
  trimConcurrency: "降速",
  headroomLabel: "余量",
  unlinkedBurn: "未关联",
  peerBurn: "他机",
  meanDt: "均值耗时",
  walWriteRate: "WAL 写入速率",
  kernelFsEvents: "内核文件事件",
  anchorLease: "官方锚点探测",
  walRamState: "WAL 与内存态",
  sessionLabel: "本次",
  opsLabel: "次写",
  tailedLabel: "增量读",
  zeroPoll: "零轮询",
  skippedLabel: "租约跳过",
  zstdArchives: "ZSTD-15 列式归档",
  compactNow: "立即归档",
  compacting: "归档中...",
  noArchives: "暂无归档块",
  colBlock: "归档块",
  colRecs: "条数",
  colRawEst: "原估算",
  colZstd: "压缩后",
  colRatio: "倍率",
  kernelWatchers: "内核监听目录",
  appendOnly: "纯追加",
  waitingNodeEngine: "等待 QUOTA·NODE IPC 连接",
  roleName: {
    probe: "探针",
    ui: "界面",
    backup: "备份",
    relay: "中继",
  },
  topicName: {
    flights: "在途",
    debits: "扣减",
    anchors: "锚点",
    curves: "曲线",
  },
  transportName: {
    lan_udp: "局域网 UDP",
    ssh_stdio: "SSH 隧道",
    wss: "WSS TLS",
    tcp_e2ee: "TCP E2EE",
  },
  profileName: {
    turbo: "极速",
    low_bw: "低流量",
    eco: "超省流",
  },
};

const EN: I18nDict = {
  brand: "QUOTA·NODE",
  classicCard: "Classic Card",
  ecoText: "Pure-Text Eco (T3)",
  forecast: "⚡Forecast",
  reset_confirmed: "↻Reset",
  banked_credit: "🎁Banked credit",
  notice: "ⓘNotice",
  verified: "✅Verified",
  markRead: "Mark Read",
  openSource: "Open Source",
  offline: "OFFLINE",
  idle: "IDLE",
  syncing: "SYNC",
  save: "SAVE",
  set: "SET",
  apply: "APPLY",
  delete: "DEL",
  all: "ALL",
  online: "ONLINE",
  glass: "GLASS",
  solid: "SOLID",
  detailed: "3-ROW",
  compact: "2-ROW",
  stacked: "STACK",
  mini: "MINI",
  iconOnly: "ICON",
  trayOnly: "TRAY",
  maxBarState: "MAX BAR",
  maxBarHint: "Auto-compresses when taskbar narrows; Tray hides bar completely",
  hideToTray: "Hide bar (Tray only)",
  restoreBar: "Restore taskbar bar",
  callsUnit: "",
  shortWindow5h: "5h",
  connectingBus: "CONNECTING...",
  pendingCheckout: "···",
  clickToExpand: "Toggle Quota Panel",
  dashboard: "DASH",
  placement: "DOCK",
  placeRight: "RIGHT",
  placeLeftStart: "LEFT",
  placeLeftEdge: "EDGE",
  placeAuto: "AUTO",
  refreshTick: "TICK",
  paceWindowLabel: "Forecast window (s)",
  trendLabel: "Long-term trend",
  windowLabel: "Window",
  paceWindowHint: "Controls pace, ETA and solid forecasts for all pools. Dashed trends are independent (30–86400s)",
  peerProtocol: "SYNC",
  modeLowBw: "LOW-BW",
  modeRealtime: "TURBO",
  modeEco: "ECO",
  linkedPeers: "PEERS",
  pktsUnit: "pkts",
  language: "LANG",
  localLabel: "LOCAL",
  remoteLabel: "REMOTE",
  serverShort: "SRV",
  paceLabel: "PACE",
  paceSafe: "OK",
  paceEtaPrefix: "~",
  paceEtaSuffix: "h",
  resetInactive: "IDLE",
  resetDaysHours: (d, h) => `${d}d ${h}h`,
  resetHoursMins: (h, m) => `${h}h ${m}m`,
  resetMins: (m) => `${m}m`,
  activeThreads: "FLIGHTS",
  noActiveThreads: "IDLE",
  chartAndLedger: "DASHBOARD →",
  tabQuota: "Quota",
  tabMesh: "Mesh & Transfer",
  tabEngine: "Engine & Storage",
  payloadRatio: "Wire Payload Ratio",
  wireWithHdr: "Incl. Headers",
  archiveRatio: "Archive Ratio",
  interNodeTransfer: "Inter-Node Transfer",
  colRoute: "Route",
  colTxRx: "TX / RX",
  colHdrPct: "Hdr %",
  medianErr: "Step residual MAE",
  focusNode: "Focus Node",
  allNodes: "All",
  ipcZeroPort: "IPC · 0-Port",
  batchPkts: "Batches",
  tabTopology: "Topology",
  tabCodec: "Codec · BW",
  tabModels: "Models",
  tabStorage: "Storage · IO",
  trajectory: "TRAJECTORY",
  flights: "FLIGHTS",
  debitLedger: "DEBIT LEDGER",
  colTime: "TIME",
  colPool: "POOL",
  colModel: "MODEL",
  colDeltaPct: "Δ%",
  colEout: "EOUT",
  colDuration: "Δt",
  seriesCodex: "GPT Smooth",
  seriesCodexStep: "GPT Server",
  seriesGemini: "Gemini Weekly",
  seriesGemini5h: "Gemini 5h",
  seriesClaude: "Claude Weekly",
  yAxisAuto: "Y: AUTO",
  yAxisFull: "Y: FULL",
  noChartData: "NO DATA IN WINDOW",
  creditsAxis: "Credits · cr",
  weeklyAxis: "Weekly · %",
  weeklyExhausted: "Weekly 0%",
  creditsBurnLabel: "CREDITS",
  exhaustedLabel: "EXHAUSTED",
  meshTopology: "MESH TOPOLOGY",
  nodeMatrix: "NODE MATRIX",
  rolesLabel: "ROLES",
  defaultProxy: "DEFAULT PROXY",
  anchorLeaseSec: "ANCHOR LEASE (S)",
  claudeAutoStart: "Claude Cycle Auto-Start",
  cyclePing: {
    on: "ON", off: "OFF", disabled: "Disabled", armed: "Armed",
    pending: "Pending", running: "Running", attempted: "Attempted", failed: "Failed", interrupted: "Interrupted",
  },
  linksLabel: "LINKS",
  addLink: "ADD LINK",
  noLinks: "NO LINKS",
  selfTag: "SELF",
  relayTag: "RLY",
  relayForward: "RELAY FORWARD",
  colNode: "NODE",
  colTransport: "TRANSPORT",
  colEndpoint: "ENDPOINT",
  colProxy: "PROXY",
  colProfile: "PROFILE",
  colRtt: "RTT",
  colTopics: "TOPICS",
  colEstCap: "ACTUAL MTD · PROJECTED / CAP",
  colAction: "ACT",
  phPeerName: "PEER NAME",
  phEndpoint: "HOST / IP:PORT / WSS",
  phProxy: "PROXY (system|direct|socks5://...)",
  phCapMb: "CAP MB/MO",
  phSshCmd: "SSH CMD (OPT)",
  wireCompression: "WIRE COMPRESSION",
  avgFrame: "AVG FRAME",
  meshRouting: "MESH ROUTING",
  e2eeEnvelope: "E2EE ENVELOPE",
  dictCount: "DICT",
  dedupLabel: "DEDUP",
  leaseSaved: "LEASE SAVED",
  predictiveResidual: "PREDICTIVE RESIDUAL |ε| (bp)",
  fixedPointSync: "FIXED-POINT SYNC",
  monthlyBudget: "MONTHLY BUDGET",
  actualMtd: "Actual MTD",
  projected: "Projected",
  budgetCoalesce: "COALESCE",
  budgetThrottled: "THROTTLED",
  budgetHardCap: "HARD CAP",
  headerInclusive: "L3/L4 HEADER-INCLUSIVE",
  noBudgetLinks: "NO BUDGET LINKS",
  stepBurnCurve: "STEP BURN CURVE",
  autoModels: "AUTO MODELS",
  crdtUpdates: "CRDT",
  dirtyGates: "DIRTY GATES",
  colTag: "TAG",
  colState: "STATE",
  colPrefill: "PREFILL",
  colDecode: "DECODE/S",
  colKappa: "κ (bp/k)",
  colSamples: "N",
  stateLocked: "LOCKED",
  stateCalibrating: "Calibrating",
  statePrior: "Prior",
  stateMixed: "Mixed",
  stateVerified: "Verified",
  stateDrifted: "Drifted",
  anchorValidation: "Official anchor validation",
  oosMae: "OOS MAE",
  relativeError: "Relative error",
  anchorBias: "Bias",
  calibrationWindows: "Windows",
  soloMixed: "Solo / Mixed",
  explainedCoverage: "Coverage",
  rejectedTotal: "Rejected / Drops",
  enduranceLabel: "ETA",
  trimConcurrency: "Trim",
  headroomLabel: "Margin",
  unlinkedBurn: "Unlinked",
  peerBurn: "Peer",
  meanDt: "MEAN Δt",
  walWriteRate: "WAL WRITE RATE",
  kernelFsEvents: "KERNEL FS EVENTS",
  anchorLease: "ANCHOR PROBES",
  walRamState: "WAL + RAM",
  sessionLabel: "SESSION",
  opsLabel: "OPS",
  tailedLabel: "TAILED",
  zeroPoll: "0 POLL",
  skippedLabel: "SKIPPED",
  zstdArchives: "ZSTD-15 ARCHIVES",
  compactNow: "COMPACT NOW",
  compacting: "COMPACTING...",
  noArchives: "NO ARCHIVES",
  colBlock: "BLOCK",
  colRecs: "RECS",
  colRawEst: "RAW EST",
  colZstd: "ZSTD",
  colRatio: "RATIO",
  kernelWatchers: "KERNEL WATCHERS",
  appendOnly: "APPEND-ONLY",
  waitingNodeEngine: "Waiting for QUOTA·NODE IPC",
  roleName: {
    probe: "PROBE",
    ui: "UI",
    backup: "BACKUP",
    relay: "RELAY",
  },
  topicName: {
    flights: "FLIGHTS",
    debits: "DEBITS",
    anchors: "ANCHORS",
    curves: "CURVES",
  },
  transportName: {
    lan_udp: "LAN UDP",
    ssh_stdio: "SSH STDIO",
    wss: "WSS TLS",
    tcp_e2ee: "TCP E2EE",
  },
  profileName: {
    turbo: "TURBO",
    low_bw: "LOW-BW",
    eco: "ECO",
  },
};

export function useI18n(lang?: string): { lang: AppLang; t: I18nDict } {
  const resolved = resolveLang(lang);
  return { lang: resolved, t: resolved === "en" ? EN : ZH };
}
