import React, { useMemo, useState } from "react";
import {
  Archive,
  ArrowLeftRight,
  Lock,
  Plus,
  Trash2,
} from "lucide-react";
import type {
  BudgetTier,
  ClusterEdgeItem,
  FittedModelItem,
  LinkTransport,
  MeshLinkItem,
  NodeRole,
  NodeTelemetryPayload,
  SyncProfile,
  SyncTopic,
} from "../types";
import type { I18nDict } from "../i18n";

const tiers: BudgetTier[] = ["normal", "coalesce", "throttled", "hard_cap"];

function budgetTier(link: MeshLinkItem | ClusterEdgeItem): BudgetTier {
  if (link.monthly_cap_mb <= 0) return "normal";
  if (link.budget_tier) return link.budget_tier;
  const pressure = Math.max(link.monthly_actual_mb ?? 0, link.monthly_est_mb ?? 0) / link.monthly_cap_mb;
  return pressure >= 1 ? "hard_cap" : pressure >= 0.85 ? "throttled" : pressure >= 0.6 ? "coalesce" : "normal";
}

function BudgetBadge({ tier, t }: { tier: BudgetTier; t: I18nDict }) {
  if (tier === "normal") return null;
  const [label, color] = {
    coalesce: [t.budgetCoalesce, "#75BDEB"],
    throttled: [t.budgetThrottled, "#E6B84C"],
    hard_cap: [t.budgetHardCap, "#FF897E"],
  }[tier];
  return (
    <span
      className="rounded-[3px] px-1.5 py-0.5 text-[10px] font-semibold leading-tight whitespace-nowrap"
      style={{ color, backgroundColor: color + "18" }}
    >
      {label}
    </span>
  );
}

const fmtMb = (mb?: number | null) => mb == null ? "—" : `${mb.toFixed(1)} MB`;
const fmtCap = (mb: number) => mb > 0 ? `${Number(mb.toFixed(2))} MB` : "∞";

const ALL_ROLES: NodeRole[] = ["probe", "ui", "backup", "relay"];
const ALL_TOPICS: SyncTopic[] = ["flights", "debits", "anchors", "curves"];
const ALL_TRANSPORTS: LinkTransport[] = ["lan_udp", "ssh_stdio", "wss", "tcp_e2ee"];
const ALL_PROFILES: SyncProfile[] = ["turbo", "low_bw", "eco"];

/** Architectural Micro-Depth Panel (Luminance-elevated L1 surface, 6px radius, subtle top highlight) */
export const ArchPanel: React.FC<{
  title?: string;
  right?: React.ReactNode;
  glowColor?: string;
  className?: string;
  bodyClassName?: string;
  children: React.ReactNode;
}> = ({ title, right, glowColor, className = "", bodyClassName = "p-4", children }) => (
  <section className={`arch-panel relative overflow-hidden ${className}`}>
    {glowColor && (
      <div
        className="pointer-events-none absolute inset-x-0 top-0 h-20 opacity-[0.08]"
        style={{
          background: `radial-gradient(ellipse 75% 100% at 50% 0%, ${glowColor}, transparent 72%)`,
        }}
      />
    )}
    {(title || right) && (
      <div className="relative z-10 flex items-center justify-between gap-3 px-4 py-2.5 border-b border-white/[0.06]">
        {title ? (
          <h3 className="text-[12px] font-semibold tracking-[0.02em] text-[#D7DCE6] truncate">
            {title}
          </h3>
        ) : (
          <span />
        )}
        {right && <div className="flex items-center gap-2.5 shrink-0">{right}</div>}
      </div>
    )}
    <div className={`relative z-10 ${bodyClassName}`}>{children}</div>
  </section>
);

function fmtBytes(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return "0 B";
  if (n < 1024) return `${Math.round(n)} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(2)} MB`;
}

function poolColor(pool: string): string {
  if (pool === "codex") return "#4EA8DE";
  if (pool === "claude") return "#E58E52";
  return "#3DD598";
}

function transportLabel(tr: string, t: I18nDict): string {
  return (t.transportName as Record<string, string>)[tr] ?? tr;
}

function profileLabel(pf: string, t: I18nDict): string {
  return (t.profileName as Record<string, string>)[pf] ?? pf;
}

/* =========================== TAB 2: MESH & TRANSFER =========================== */

export const MeshTransferPage: React.FC<{
  telemetry: NodeTelemetryPayload;
  t: I18nDict;
  onUpdateNodeConfig: (patch: {
    roles?: NodeRole[];
    default_proxy?: string;
    anchor_lease_sec?: number;
    claude_auto_start_cycle?: boolean;
  }) => Promise<void>;
  onUpsertLink: (link: MeshLinkItem) => Promise<boolean>;
  onDeleteLink: (id: string) => Promise<void>;
}> = ({ telemetry, t, onUpdateNodeConfig, onUpsertLink, onDeleteLink }) => {
  const { node, links, codec } = telemetry;
  const ping = telemetry.probe?.claude_cycle_ping;
  const enabled = node.claude_auto_start_cycle ?? false;
  const pingState = enabled ? ping?.state ?? "armed" : "disabled";
  const failed = pingState === "attempted" && ping?.last_outcome?.startsWith("err:");
  const interrupted = pingState === "attempted" && ping?.last_outcome === "interrupted";
  const pingLabel = interrupted ? t.cyclePing.interrupted : failed ? t.cyclePing.failed : t.cyclePing[pingState];
  const pingStatus = pingState === "attempted" && ping?.last_model
    ? `${pingLabel} · ${ping.last_model}` : pingLabel;
  const [proxyDraft, setProxyDraft] = useState(node.default_proxy || "system");
  const [leaseDraft, setLeaseDraft] = useState(String(node.anchor_lease_sec ?? 120));
  const [showAdd, setShowAdd] = useState(false);
  const [focusNode, setFocusNode] = useState<string>("__all__");

  const [newPeer, setNewPeer] = useState("");
  const [newTransport, setNewTransport] = useState<LinkTransport>("ssh_stdio");
  const [newEndpoint, setNewEndpoint] = useState("");
  const [newRemoteCmd, setNewRemoteCmd] = useState("");
  const [newProxy, setNewProxy] = useState("default");
  const [newProfile, setNewProfile] = useState<SyncProfile>("low_bw");
  const [newCapMb, setNewCapMb] = useState("50");
  const [newRelay, setNewRelay] = useState(true);
  const [newTopics, setNewTopics] = useState<SyncTopic[]>(ALL_TOPICS);

  // Unified cluster edges (local links + peer-reported LinkDigest edges!)
  const clusterEdges: ClusterEdgeItem[] = useMemo(() => {
    if (telemetry.cluster_edges && telemetry.cluster_edges.length > 0) {
      return telemetry.cluster_edges;
    }
    return links.map((lk) => {
      const txB = lk.tx_wire_bytes ?? 0;
      const rxB = lk.rx_wire_bytes ?? 0;
      const txP = lk.tx_packets ?? 0;
      const rxP = lk.rx_packets ?? 0;
      const hdr = (txP + rxP) * 52;
      const tot = txB + rxB + hdr;
      return {
        src_node: node.display_name,
        dst_node: lk.peer_name,
        link_id: lk.id,
        is_local: true,
        transport: lk.transport,
        profile: lk.profile,
        online: Boolean(lk.online),
        rtt_ms: lk.rtt_ms,
        tx_bytes: txB,
        rx_bytes: rxB,
        tx_packets: txP,
        rx_packets: rxP,
        header_pct: tot > 0 ? Math.round((hdr / tot) * 1000) / 10 : 0,
        monthly_actual_mb: lk.monthly_actual_mb,
        monthly_est_mb: lk.monthly_est_mb ?? 0,
        budget_tier: lk.budget_tier,
        effective_coalesce_ms: lk.effective_coalesce_ms,
        monthly_cap_mb: lk.monthly_cap_mb,
        relay_forward: lk.relay_forward,
      };
    });
  }, [telemetry.cluster_edges, links, node.display_name]);

  // All unique nodes in the mesh
  const allNodeNames = useMemo(() => {
    const set = new Set<string>([node.display_name]);
    for (const e of clusterEdges) {
      set.add(e.src_node);
      set.add(e.dst_node);
    }
    return Array.from(set);
  }, [clusterEdges, node.display_name]);

  // Scalable topology: if > 6 nodes and no focus selected, auto-focus local node; user can switch any node!
  const effectiveFocus =
    allNodeNames.length > 6 && focusNode === "__all__" ? node.display_name : focusNode;

  const visibleEdges = useMemo(() => {
    if (effectiveFocus === "__all__") return clusterEdges;
    return clusterEdges.filter(
      (e) => e.src_node === effectiveFocus || e.dst_node === effectiveFocus
    );
  }, [clusterEdges, effectiveFocus]);

  const visibleNodes = useMemo(() => {
    const set = new Set<string>();
    if (effectiveFocus === "__all__") {
      allNodeNames.forEach((n) => set.add(n));
    } else {
      set.add(effectiveFocus);
      visibleEdges.forEach((e) => {
        set.add(e.src_node);
        set.add(e.dst_node);
      });
    }
    return Array.from(set);
  }, [allNodeNames, effectiveFocus, visibleEdges]);

  const toggleRole = (r: NodeRole) => {
    const has = node.roles.includes(r);
    const next = has ? node.roles.filter((x) => x !== r) : [...node.roles, r];
    if (next.length > 0) void onUpdateNodeConfig({ roles: next });
  };

  const toggleNewTopic = (topic: SyncTopic) => {
    setNewTopics((prev) =>
      prev.includes(topic) ? prev.filter((x) => x !== topic) : [...prev, topic]
    );
  };

  const submitNewLink = async () => {
    if (!newPeer.trim() || !newEndpoint.trim()) return;
    const uid =
      typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
        ? crypto.randomUUID().slice(0, 8)
        : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
    const created = await onUpsertLink({
      id: `link-${uid}`,
      peer_name: newPeer.trim(),
      transport: newTransport,
      endpoint: newEndpoint.trim(),
      remote_cmd: newRemoteCmd.trim() || null,
      proxy: newProxy.trim() || "default",
      profile: newProfile,
      enabled: true,
      send_topics: newTopics,
      recv_topics: newTopics,
      relay_forward: newRelay,
      monthly_cap_mb: Math.max(0, Number(newCapMb) || 0),
      coalesce_ms: newProfile === "eco" ? 800 : newProfile === "low_bw" ? 300 : 0,
    });
    if (!created) return;
    setNewPeer("");
    setNewEndpoint("");
    setNewRemoteCmd("");
    setShowAdd(false);
  };

  const payloadRatio = codec.payload_compression_ratio ?? codec.compression_ratio ?? null;
  const totalWireRatio = codec.total_wire_ratio ?? codec.compression_ratio ?? null;
  const avgPlain = codec.avg_plain_bytes ?? codec.avg_frame_bytes ?? null;
  const onlineCount = links.filter((l) => l.online).length;
  const capped = links.filter((l) => l.monthly_cap_mb > 0);
  const cappedActualMb = capped.every((l) => l.monthly_actual_mb != null)
    ? capped.reduce((sum, l) => sum + (l.monthly_actual_mb ?? 0), 0)
    : null;
  const cappedEstMb = capped.reduce((sum, l) => sum + (l.monthly_est_mb ?? 0), 0);
  const cappedLimitMb = capped.reduce((sum, l) => sum + l.monthly_cap_mb, 0);
  const highestTier = capped.reduce<BudgetTier>((highest, link) => {
    const tier = budgetTier(link);
    return tiers.indexOf(tier) > tiers.indexOf(highest) ? tier : highest;
  }, "normal");
  const totalPackets = (codec.packets_tx ?? 0) + (codec.packets_rx ?? 0);
  const totalFrames = codec.frames_tx + codec.frames_rx;

  // Compute crisp, legible coordinates in a wide 760x270 canvas (renders at ~1:1 CSS px -> 12.5px real text!)
  const W = 760;
  const H = 264;
  const nodePositions = useMemo(() => {
    const map = new Map<string, { x: number; y: number; isSelf: boolean }>();
    const centerName =
      effectiveFocus === "__all__" ? node.display_name : effectiveFocus;
    const others = visibleNodes.filter((n) => n !== centerName);
    const cx = W / 2;
    const cy = H / 2;
    map.set(centerName, { x: cx, y: cy, isSelf: centerName === node.display_name });

    if (others.length === 1) {
      map.set(others[0], { x: W - 130, y: cy, isSelf: others[0] === node.display_name });
      map.set(centerName, { x: 140, y: cy, isSelf: centerName === node.display_name });
    } else if (others.length === 2) {
      map.set(others[0], { x: 118, y: cy, isSelf: others[0] === node.display_name });
      map.set(others[1], { x: W - 118, y: cy, isSelf: others[1] === node.display_name });
    } else if (others.length <= 4) {
      const leftCount = Math.ceil(others.length / 2);
      const rightCount = others.length - leftCount;
      others.slice(0, leftCount).forEach((name, idx) => {
        const y = ((idx + 1) / (leftCount + 1)) * H;
        map.set(name, { x: 118, y, isSelf: name === node.display_name });
      });
      others.slice(leftCount).forEach((name, idx) => {
        const y = ((idx + 1) / (rightCount + 1)) * H;
        map.set(name, { x: W - 118, y, isSelf: name === node.display_name });
      });
    } else {
      others.forEach((name, idx) => {
        const angle = (2 * Math.PI * idx) / others.length - Math.PI / 2;
        map.set(name, {
          x: cx + 265 * Math.cos(angle),
          y: cy + 94 * Math.sin(angle),
          isSelf: name === node.display_name,
        });
      });
    }
    return map;
  }, [visibleNodes, effectiveFocus, node.display_name]);

  return (
    <div className="space-y-4">
      {/* Row 1: 4 Hero Metrics (Wire Compression Ratio stands tall & separate from Storage!) */}
      <div className="grid grid-cols-2 lg:grid-cols-4 gap-3">
        <ArchPanel glowColor="#E6B84C" bodyClassName="p-4">
          <div className="text-[11px] font-medium text-[#9AA3B2]">{t.payloadRatio}</div>
          <div className="mt-2 flex items-baseline gap-1.5 font-mono tabular-nums">
            <span className="text-[32px] font-bold tracking-[-0.03em] text-[#EDF0F5] leading-none">
              {payloadRatio !== null ? payloadRatio.toFixed(1) : "—"}
            </span>
            {payloadRatio !== null && (
              <span className="text-[16px] font-semibold text-[#E6B84C]">×</span>
            )}
          </div>
          <div className="mt-2.5 flex items-center justify-between text-[11px] text-[#7D8799] tabular-nums">
            <span>{avgPlain !== null ? `${avgPlain.toFixed(1)} B/frame` : "—"}</span>
            <span>
              {t.wireWithHdr} {totalWireRatio !== null ? `${totalWireRatio.toFixed(1)}×` : "—"}
            </span>
          </div>
        </ArchPanel>

        <ArchPanel bodyClassName="p-4">
          <div className="text-[11px] font-medium text-[#9AA3B2]">{t.meshTopology}</div>
          <div className="mt-2 flex items-baseline gap-1.5 font-mono tabular-nums">
            <span className="text-[32px] font-bold tracking-[-0.03em] text-[#EDF0F5] leading-none">
              {onlineCount}
            </span>
            <span className="text-[15px] font-medium text-[#687182]">/ {links.length}</span>
          </div>
          <div className="mt-2.5 flex items-center justify-between text-[11px] text-[#7D8799]">
            <span className="inline-flex items-center gap-1 text-[#9AA3B2]">
              <Lock className="w-3 h-3 text-[#E6B84C]" />
              ChaCha20-Poly1305
            </span>
            <span className="tabular-nums">{allNodeNames.length} {t.colNode}</span>
          </div>
        </ArchPanel>

        <ArchPanel
          glowColor={highestTier === "hard_cap" ? "#FF897E" : highestTier === "throttled" ? "#E6B84C" : undefined}
          bodyClassName="p-4"
        >
          <div className="flex flex-wrap items-center justify-between gap-1 text-[11px] font-medium text-[#9AA3B2]">
            <span title={t.headerInclusive}>{t.monthlyBudget}</span>
            <BudgetBadge tier={highestTier} t={t} />
          </div>
          {capped.length ? (
            <>
              <div className="mt-2 flex flex-wrap items-baseline gap-x-2">
                <span className="font-mono text-[26px] font-bold tracking-tight text-[#EDF0F5] leading-none tabular-nums">
                  {fmtMb(cappedActualMb)}
                </span>
                <span className="text-[11px] text-[#9AA3B2]">{t.actualMtd}</span>
              </div>
              <div className="mt-2.5 flex flex-wrap items-center justify-between gap-x-1 text-[11px] text-[#9AA3B2]">
                <span>{t.projected}</span>
                <span className="font-mono tabular-nums text-[#C6CEDD]">
                  {fmtMb(cappedEstMb)} / {fmtCap(cappedLimitMb)}
                </span>
              </div>
            </>
          ) : (
            <div className="mt-4 text-[12px] text-[#9AA3B2]">{t.noBudgetLinks}</div>
          )}
        </ArchPanel>

        <ArchPanel bodyClassName="p-4">
          <div className="text-[11px] font-medium text-[#9AA3B2]">{t.batchPkts}</div>
          <div className="mt-2 flex items-baseline gap-1.5 font-mono tabular-nums">
            <span className="text-[32px] font-bold tracking-[-0.03em] text-[#EDF0F5] leading-none">
              {totalPackets || totalFrames}
            </span>
            <span className="text-[13px] font-medium text-[#687182]">
              / {totalFrames} f
            </span>
          </div>
          <div className="mt-2.5 flex items-center justify-between text-[11px] text-[#7D8799] tabular-nums">
            <span>
              {t.dictCount} {codec.dict_models_count}
            </span>
            <span>
              {t.relayTag} {codec.relayed_frames} · {t.dedupLabel} {codec.dedup_dropped}
            </span>
          </div>
        </ArchPanel>
      </div>

      {/* Row 2: Large-Font Adaptive Topology + Local Node Matrix */}
      <div className="grid grid-cols-1 lg:grid-cols-12 gap-3">
        <ArchPanel
          title={t.meshTopology}
          className="lg:col-span-8"
          bodyClassName="p-3 bg-[#101318]"
          right={
            <div className="flex items-center gap-1.5">
              {allNodeNames.length > 3 && (
                <select
                  value={effectiveFocus}
                  onChange={(e) => setFocusNode(e.target.value)}
                  className="arch-control px-2 py-1 text-[11px] text-[#D7DCE6] outline-none cursor-pointer"
                >
                  {allNodeNames.length <= 6 && (
                    <option value="__all__">{t.allNodes}</option>
                  )}
                  {allNodeNames.map((n) => (
                    <option key={n} value={n}>
                      {t.focusNode}: {n}
                    </option>
                  ))}
                </select>
              )}
              <span className="text-[11px] text-[#7D8799] font-mono tabular-nums">
                {visibleEdges.length} {t.linksLabel}
              </span>
            </div>
          }
        >
          <div className="relative w-full h-[264px] select-none overflow-hidden">
            {/* Clean Hairline SVG Edges (1:1 aspect ratio matching container so fonts are crisp >= 11px!) */}
            <svg
              viewBox={`0 0 ${W} ${H}`}
              className="w-full h-full block"
              preserveAspectRatio="xMidYMid meet"
            >
              {/* Subtle reference axes */}
              <line x1={24} y1={H / 2} x2={W - 24} y2={H / 2} stroke="rgba(255,255,255,0.03)" />
              <line x1={W / 2} y1={18} x2={W / 2} y2={H - 18} stroke="rgba(255,255,255,0.03)" />

              {/* Edges */}
              {visibleEdges.map((edge, idx) => {
                const a = nodePositions.get(edge.src_node);
                const b = nodePositions.get(edge.dst_node);
                if (!a || !b) return null;
                const mx = (a.x + b.x) / 2;
                const my = (a.y + b.y) / 2;
                const active = edge.online;
                // Dark cockpit rule: calm hairline normally, restrained amber pulse when active
                const lineColor = active
                  ? edge.profile === "turbo"
                    ? "#3DD598"
                    : "#E6B84C"
                  : "#3E4452";
                const rttText =
                  edge.rtt_ms !== null && edge.rtt_ms !== undefined
                    ? `${edge.rtt_ms.toFixed(1)} ms`
                    : active
                      ? t.online
                      : t.offline;
                const trText = transportLabel(edge.transport, t);
                const dx = Math.abs(b.x - a.x);
                const dy = Math.abs(b.y - a.y);
                const isHorizontal = dx > dy * 1.4;
                const pillY = isHorizontal ? my - 26 : my;
                return (
                  <g key={`${edge.link_id}-${idx}`}>
                    <line
                      x1={a.x}
                      y1={a.y}
                      x2={b.x}
                      y2={b.y}
                      stroke={lineColor}
                      strokeOpacity={active ? 0.65 : 0.28}
                      strokeWidth={active ? 1.8 : 1.2}
                      className={active ? "geo-flow-line" : ""}
                    />
                    {/* Crisp pill callout cleanly clear of node cards (>=11px legible text!) */}
                    <rect
                      x={mx - 46}
                      y={pillY - 19}
                      width={92}
                      height={36}
                      rx={5}
                      fill="#15181E"
                      stroke={active ? "rgba(255,255,255,0.14)" : "rgba(255,255,255,0.06)"}
                      strokeWidth={1}
                    />
                    <text
                      x={mx}
                      y={pillY - 4}
                      textAnchor="middle"
                      fill="#C6CEDD"
                      fontSize={10.8}
                      fontWeight={500}
                    >
                      {trText}
                    </text>
                    <text
                      x={mx}
                      y={pillY + 11}
                      textAnchor="middle"
                      fill={active ? lineColor : "#687182"}
                      fontSize={11.5}
                      fontWeight={600}
                      fontFamily="ui-monospace, SFMono-Regular, monospace"
                    >
                      {rttText}
                    </text>
                  </g>
                );
              })}

              {/* Architectural Node Cards (Wide rounded rectangles — plenty of room for 13px text!) */}
              {visibleNodes.map((name) => {
                const pos = nodePositions.get(name);
                if (!pos) return null;
                const isSelf = pos.isSelf;
                const linkMeta = links.find((l) => l.peer_name === name);
                const online = isSelf ? true : Boolean(linkMeta?.online);
                const cardW = isSelf ? 168 : 162;
                const cardH = 66;
                const x0 = pos.x - cardW / 2;
                const y0 = pos.y - cardH / 2;
                const subLine = isSelf
                  ? `${t.selfTag} · v${node.version}`
                  : linkMeta
                    ? `${(linkMeta.monthly_est_mb ?? 0).toFixed(1)} / ${linkMeta.monthly_cap_mb || "∞"} MB`
                    : t.relayTag;

                return (
                  <g
                    key={`node-${name}`}
                    onClick={() =>
                      allNodeNames.length > 3 &&
                      setFocusNode((prev) => (prev === name ? "__all__" : name))
                    }
                    style={{ cursor: allNodeNames.length > 3 ? "pointer" : "default" }}
                  >
                    <rect
                      x={x0}
                      y={y0}
                      width={cardW}
                      height={cardH}
                      rx={6}
                      fill={isSelf ? "#191D26" : "#15181E"}
                      stroke={
                        isSelf
                          ? "rgba(230,184,76,0.55)"
                          : online
                            ? "rgba(255,255,255,0.16)"
                            : "rgba(255,255,255,0.07)"
                      }
                      strokeWidth={isSelf ? 1.5 : 1}
                    />
                    {/* Subtle status dot */}
                    <circle
                      cx={x0 + 16}
                      cy={y0 + 23}
                      r={4}
                      fill={isSelf ? "#E6B84C" : online ? "#3DD598" : "#555E70"}
                    />
                    <text
                      x={x0 + 28}
                      y={y0 + 27}
                      fill="#EDF0F5"
                      fontSize={12.5}
                      fontWeight={600}
                    >
                      {name.length > 16 ? `${name.slice(0, 15)}…` : name}
                    </text>
                    <text
                      x={x0 + 16}
                      y={y0 + 48}
                      fill={isSelf ? "#E6B84C" : "#9AA3B2"}
                      fontSize={11}
                      fontFamily="ui-monospace, SFMono-Regular, monospace"
                    >
                      {subLine}
                    </text>
                  </g>
                );
              })}
            </svg>
          </div>
        </ArchPanel>

        {/* Local Node Configuration Matrix */}
        <ArchPanel title={t.nodeMatrix} className="lg:col-span-4" bodyClassName="p-4 space-y-3.5">
          <div>
            <div className="text-[11px] font-medium text-[#9AA3B2] mb-2">{t.rolesLabel}</div>
            <div className="flex flex-wrap gap-1.5">
              {ALL_ROLES.map((r) => {
                const on = node.roles.includes(r);
                return (
                  <button
                    key={r}
                    type="button"
                    onClick={() => toggleRole(r)}
                    className={`px-2.5 py-1 text-[11.5px] font-medium rounded-[4px] border cursor-pointer transition-colors ${
                      on
                        ? "bg-[#E6B84C]/15 text-[#E6B84C] border-[#E6B84C]/40"
                        : "bg-[#1D2129] text-[#8A94A6] border-white/[0.07] hover:text-[#EDF0F5]"
                    }`}
                  >
                    {t.roleName[r]}
                  </button>
                );
              })}
            </div>
          </div>

          <div>
            <div className="text-[11px] font-medium text-[#9AA3B2] mb-1.5">{t.defaultProxy}</div>
            <div className="flex gap-1.5">
              <input
                value={proxyDraft}
                onChange={(e) => setProxyDraft(e.target.value)}
                placeholder={t.phProxy}
                className="flex-1 min-w-0 px-2.5 py-1.5 text-[12px] font-mono bg-[#0E1014] border border-white/[0.09] rounded-[4px] text-[#EDF0F5] outline-none focus:border-[#E6B84C]/60"
              />
              <button
                type="button"
                onClick={() => void onUpdateNodeConfig({ default_proxy: proxyDraft })}
                className="arch-control px-3 py-1.5 text-[11.5px] font-medium text-[#EDF0F5] cursor-pointer"
              >
                {t.apply}
              </button>
            </div>
          </div>

          <div>
            <div className="text-[11px] font-medium text-[#9AA3B2] mb-1.5">{t.anchorLeaseSec}</div>
            <div className="flex gap-1.5">
              <input
                type="number"
                min={15}
                max={900}
                value={leaseDraft}
                onChange={(e) => setLeaseDraft(e.target.value)}
                className="flex-1 px-2.5 py-1.5 text-[12px] font-mono bg-[#0E1014] border border-white/[0.09] rounded-[4px] text-[#EDF0F5] tabular-nums outline-none focus:border-[#E6B84C]/60"
              />
              <button
                type="button"
                onClick={() =>
                  void onUpdateNodeConfig({ anchor_lease_sec: Number(leaseDraft) || 120 })
                }
                className="arch-control px-3 py-1.5 text-[11.5px] font-medium text-[#EDF0F5] cursor-pointer"
              >
                {t.set}
              </button>
            </div>
          </div>

          <div className="flex items-center gap-2 text-[11px]">
            <span className="shrink-0 font-medium text-[#9AA3B2]">{t.claudeAutoStart}</span>
            <span
              title={pingStatus}
              className={`ml-auto truncate rounded bg-white/[0.04] px-1.5 py-1 font-mono ${failed ? "text-[#F472B6]" : "text-[#9AA3B2]"}`}
            >
              {pingStatus}
            </span>
            <button
              type="button"
              role="switch"
              aria-label={t.claudeAutoStart}
              aria-checked={enabled}
              disabled={node.claude_auto_start_cycle === undefined}
              onClick={() => void onUpdateNodeConfig({ claude_auto_start_cycle: !enabled })}
              className={`arch-control shrink-0 px-3 py-1.5 font-mono cursor-pointer ${enabled ? "text-[#E6B84C]" : "text-[#9AA3B2]"}`}
            >
              {enabled ? t.cyclePing.on : t.cyclePing.off}
            </button>
          </div>

          <div className="pt-2 border-t border-white/[0.06] flex items-center justify-between text-[11px] font-mono text-[#7D8799]">
            <span>{telemetry.transport === "HTTP" ? "HTTP" : t.ipcZeroPort}</span>
            <span>
              {node.os}/{node.arch}
            </span>
          </div>
        </ArchPanel>
      </div>

      {/* Row 3: Inter-Node Transfer Matrix (Node A <-> Node B) + Add Link */}
      <ArchPanel
        title={t.interNodeTransfer}
        bodyClassName="p-0"
        right={
          <button
            type="button"
            onClick={() => setShowAdd((v) => !v)}
            className={`inline-flex items-center gap-1.5 px-2.5 py-1 text-[11.5px] font-medium rounded-[4px] border cursor-pointer transition-colors ${
              showAdd
                ? "bg-[#E6B84C]/15 text-[#E6B84C] border-[#E6B84C]/40"
                : "arch-control text-[#EDF0F5]"
            }`}
          >
            <Plus className="w-3.5 h-3.5" />
            {t.addLink}
          </button>
        }
      >
        {showAdd && (
          <div className="p-4 border-b border-white/[0.07] bg-[#11141A] grid grid-cols-2 md:grid-cols-4 gap-2.5 text-[12px]">
            <input
              value={newPeer}
              onChange={(e) => setNewPeer(e.target.value)}
              placeholder={t.phPeerName}
              className="px-2.5 py-1.5 bg-[#0E1014] border border-white/[0.09] rounded-[4px] text-[#EDF0F5] outline-none focus:border-[#E6B84C]/60"
            />
            <select
              value={newTransport}
              onChange={(e) => setNewTransport(e.target.value as LinkTransport)}
              className="px-2.5 py-1.5 bg-[#0E1014] border border-white/[0.09] rounded-[4px] text-[#EDF0F5] outline-none"
            >
              {ALL_TRANSPORTS.map((tr) => (
                <option key={tr} value={tr}>
                  {t.transportName[tr]}
                </option>
              ))}
            </select>
            <input
              value={newEndpoint}
              onChange={(e) => setNewEndpoint(e.target.value)}
              placeholder={t.phEndpoint}
              className="px-2.5 py-1.5 font-mono bg-[#0E1014] border border-white/[0.09] rounded-[4px] text-[#EDF0F5] outline-none focus:border-[#E6B84C]/60"
            />
            <input
              value={newProxy}
              onChange={(e) => setNewProxy(e.target.value)}
              placeholder={t.phProxy}
              className="px-2.5 py-1.5 font-mono bg-[#0E1014] border border-white/[0.09] rounded-[4px] text-[#EDF0F5] outline-none focus:border-[#E6B84C]/60"
            />
            <select
              value={newProfile}
              onChange={(e) => setNewProfile(e.target.value as SyncProfile)}
              className="px-2.5 py-1.5 bg-[#0E1014] border border-white/[0.09] rounded-[4px] text-[#EDF0F5] outline-none"
            >
              {ALL_PROFILES.map((pf) => (
                <option key={pf} value={pf}>
                  {t.profileName[pf]}
                </option>
              ))}
            </select>
            <input
              value={newCapMb}
              onChange={(e) => setNewCapMb(e.target.value)}
              placeholder={t.phCapMb}
              className="px-2.5 py-1.5 font-mono bg-[#0E1014] border border-white/[0.09] rounded-[4px] text-[#EDF0F5] outline-none"
            />
            <input
              value={newRemoteCmd}
              onChange={(e) => setNewRemoteCmd(e.target.value)}
              placeholder={t.phSshCmd}
              className="px-2.5 py-1.5 font-mono bg-[#0E1014] border border-white/[0.09] rounded-[4px] text-[#EDF0F5] col-span-2 outline-none"
            />
            <div className="col-span-2 md:col-span-4 flex items-center justify-between gap-2 flex-wrap pt-1">
              <div className="flex items-center gap-1.5 flex-wrap">
                {ALL_TOPICS.map((tp) => {
                  const on = newTopics.includes(tp);
                  return (
                    <button
                      key={tp}
                      type="button"
                      onClick={() => toggleNewTopic(tp)}
                      className={`px-2 py-0.5 text-[11px] rounded-[4px] border cursor-pointer ${
                        on
                          ? "bg-[#E6B84C]/15 text-[#E6B84C] border-[#E6B84C]/40"
                          : "bg-[#1D2129] text-[#8A94A6] border-white/[0.07]"
                      }`}
                    >
                      {t.topicName[tp]}
                    </button>
                  );
                })}
                <label className="inline-flex items-center gap-1.5 ml-2 text-[11.5px] text-[#9AA3B2] cursor-pointer">
                  <input
                    type="checkbox"
                    checked={newRelay}
                    onChange={(e) => setNewRelay(e.target.checked)}
                    className="accent-[#E6B84C]"
                  />
                  {t.relayForward}
                </label>
              </div>
              <button
                type="button"
                onClick={() => void submitNewLink()}
                className="px-4 py-1.5 text-[12px] font-semibold bg-[#E6B84C] text-[#0E1014] rounded-[4px] hover:bg-[#EEC665] cursor-pointer"
              >
                {t.save}
              </button>
            </div>
          </div>
        )}

        <div className="overflow-x-auto">
          <table className="w-full text-[12px] tabular-nums">
            <thead className="text-[11px] text-[#7D8799] border-b border-white/[0.06] bg-[#12151B]">
              <tr>
                <th className="text-left font-medium px-4 py-2.5">{t.colRoute}</th>
                <th className="text-left font-medium px-3 py-2.5">{t.colTransport}</th>
                <th className="text-right font-medium px-3 py-2.5">{t.colRtt}</th>
                <th className="text-right font-medium px-3 py-2.5">{t.colTxRx}</th>
                <th className="text-right font-medium px-3 py-2.5">{t.colHdrPct}</th>
                <th className="text-left font-medium px-3 py-2.5 min-w-[220px]">{t.colEstCap}</th>
                <th className="text-right font-medium px-4 py-2.5">{t.colAction}</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-white/[0.05]">
              {clusterEdges.length === 0 ? (
                <tr>
                  <td colSpan={7} className="px-4 py-6 text-center text-[#687182]">
                    {t.noLinks}
                  </td>
                </tr>
              ) : (
                clusterEdges.map((edge) => {
                  const canDelete =
                    edge.is_local &&
                    edge.deletable !== false &&
                    !edge.link_id.startsWith("ws-in-") &&
                    !edge.link_id.startsWith("stdio-in-");
                  const cap = edge.monthly_cap_mb;
                  const pct = cap > 0 ? Math.min(100, (edge.monthly_est_mb / cap) * 100) : 0;
                  const tier = budgetTier(edge);
                  const bar = tier === "hard_cap" ? "#FF897E" : tier === "throttled" ? "#E6B84C" : "#4EA8DE";
                  return (
                    <tr
                      key={edge.link_id}
                      className="hover:bg-white/[0.025] transition-colors"
                    >
                      <td className="px-4 py-2.5">
                        <div className="flex items-center gap-2">
                          <span
                            className={`w-2 h-2 rounded-full shrink-0 ${
                              edge.online ? "bg-[#3DD598]" : "bg-[#4E5668]"
                            }`}
                          />
                          <span className="font-medium text-[#EDF0F5]">{edge.src_node}</span>
                          <ArrowLeftRight className="w-3.5 h-3.5 text-[#687182] shrink-0" />
                          <span className="font-medium text-[#EDF0F5]">{edge.dst_node}</span>
                          {!edge.is_local && (
                            <span className="text-[10.5px] px-1.5 py-0.5 rounded-[3px] bg-[#1D2129] text-[#9AA3B2]">
                              {t.relayTag}
                            </span>
                          )}
                        </div>
                      </td>
                      <td className="px-3 py-2.5 text-[#9AA3B2] font-mono text-[11.5px]">
                        {transportLabel(edge.transport, t)}
                        <span className="text-[#687182]"> · {profileLabel(edge.profile, t)}</span>
                      </td>
                      <td className="px-3 py-2.5 text-right font-mono">
                        {edge.rtt_ms !== null && edge.rtt_ms !== undefined ? (
                          <span className="text-[#EDF0F5]">{edge.rtt_ms.toFixed(1)} ms</span>
                        ) : (
                          <span className="text-[#687182]">—</span>
                        )}
                      </td>
                      <td className="px-3 py-2.5 text-right font-mono text-[#C6CEDD]">
                        {fmtBytes(edge.tx_bytes)} / {fmtBytes(edge.rx_bytes)}
                      </td>
                      <td className="px-3 py-2.5 text-right font-mono text-[#9AA3B2]">
                        {edge.header_pct.toFixed(0)}%
                      </td>
                      <td className="px-3 py-2.5">
                        <div className="flex items-center justify-between gap-2 text-[11px]">
                          <span className="text-[#9AA3B2]">{t.actualMtd}</span>
                          <BudgetBadge tier={tier} t={t} />
                          <span className="font-mono text-[#EDF0F5] whitespace-nowrap">{fmtMb(edge.monthly_actual_mb)}</span>
                        </div>
                        <div className="mt-1 flex items-center justify-between gap-2 text-[11px] text-[#9AA3B2]">
                          <span>{t.projected}</span>
                          <span className="font-mono whitespace-nowrap">
                            <span className="text-[#C6CEDD]">{fmtMb(edge.monthly_est_mb)}</span> / {fmtCap(cap)}
                          </span>
                        </div>
                        {cap > 0 && (
                          <div className="mt-1.5 h-[4px] rounded-full bg-[#0E1014] overflow-hidden">
                            <div
                              className="h-full rounded-full transition-[width] duration-300"
                              style={{ width: `${pct}%`, backgroundColor: bar }}
                            />
                          </div>
                        )}
                      </td>
                      <td className="px-4 py-2.5 text-right">
                        {canDelete ? (
                          <button
                            type="button"
                            onClick={() => void onDeleteLink(edge.link_id)}
                            className="p-1.5 rounded-[4px] text-[#7D8799] hover:text-[#E58E52] hover:bg-white/[0.05] cursor-pointer"
                            title={t.delete}
                          >
                            <Trash2 className="w-3.5 h-3.5" />
                          </button>
                        ) : (
                          <span className="text-[11px] text-[#687182]">—</span>
                        )}
                      </td>
                    </tr>
                  );
                })
              )}
            </tbody>
          </table>
        </div>
      </ArchPanel>
    </div>
  );
};

/* =========================== TAB 3: ENGINE & STORAGE =========================== */

const fmtPct = (n?: number | null, digits = 3) =>
  n == null ? "—" : `${n.toFixed(digits)}%`;

function FitBadge({ status, t }: { status: FittedModelItem["status"]; t: I18nDict }) {
  const states: Record<FittedModelItem["status"], [string, string]> = {
    prior: [t.statePrior, "#9AA3B2"],
    calibrating: [t.stateCalibrating, "#E6B84C"],
    mixed: [t.stateMixed, "#75BDEB"],
    verified: [t.stateVerified, "#3DD598"],
    drifted: [t.stateDrifted, "#FF897E"],
    locked: [t.stateLocked, "#9AA3B2"],
  };
  const [label, color] = states[status] ?? ["—", "#9AA3B2"];
  return (
    <span
      className="inline-block whitespace-nowrap rounded-[3px] px-2 py-0.5 text-[11px] font-medium"
      style={{ color, backgroundColor: color + "18" }}
    >
      {label}
    </span>
  );
}

export const EngineStoragePage: React.FC<{
  telemetry: NodeTelemetryPayload;
  t: I18nDict;
  onCompactArchive: () => Promise<void>;
}> = ({ telemetry, t, onCompactArchive }) => {
  const { fitting, storage, probe, codec } = telemetry;
  const [compacting, setCompacting] = useState(false);

  const doCompact = async () => {
    setCompacting(true);
    try {
      await onCompactArchive();
    } finally {
      setCompacting(false);
    }
  };

  // Pure honest big numbers (zero gimmicky comparison widgets)
  const archiveRatio =
    storage.archive_compression_ratio && storage.archive_compression_ratio > 0
      ? storage.archive_compression_ratio
      : storage.archive_total_compressed_bytes > 0
        ? storage.archive_total_raw_est_bytes / storage.archive_total_compressed_bytes
        : null;

  const meanErrBp = useMemo(() => {
    const weighted = fitting.models.filter((m) => m.residual_samples > 0);
    if (weighted.length === 0) return null;
    const totalN = weighted.reduce((a, m) => a + m.residual_samples, 0);
    const totalSum = weighted.reduce((a, m) => a + m.mae_bp * m.residual_samples, 0);
    return totalN > 0 ? totalSum / totalN : null;
  }, [fitting.models]);

  const hist = codec.residual_hist || [0, 0, 0, 0, 0, 0];
  const histLabels = ["≤0.02", "0.05", "0.10", "0.25", "0.50", ">0.50"];
  const histMax = Math.max(1, ...hist);

  return (
    <div className="space-y-4">
      {/* Row 1: 4 Pure Hero Numbers (Local Archive Ratio stands proudly on its own!) */}
      <div className="grid grid-cols-2 lg:grid-cols-4 gap-3">
        <ArchPanel glowColor="#3DD598" bodyClassName="p-4">
          <div className="text-[11px] font-medium text-[#9AA3B2]">{t.archiveRatio}</div>
          <div className="mt-2 flex items-baseline gap-1.5 font-mono tabular-nums">
            <span className="text-[32px] font-bold tracking-[-0.03em] text-[#EDF0F5] leading-none">
              {archiveRatio !== null ? archiveRatio.toFixed(1) : "—"}
            </span>
            {archiveRatio !== null && (
              <span className="text-[16px] font-semibold text-[#3DD598]">×</span>
            )}
          </div>
          <div className="mt-2.5 flex items-center justify-between text-[11px] text-[#7D8799] tabular-nums">
            <span>{fmtBytes(storage.archive_total_compressed_bytes)}</span>
            <span>{storage.archive_blocks.length} {t.colBlock}</span>
          </div>
        </ArchPanel>

        <ArchPanel bodyClassName="p-4">
          <div className="text-[11px] font-medium text-[#9AA3B2]">{t.walWriteRate}</div>
          <div className="mt-2 flex items-baseline gap-1.5 font-mono tabular-nums">
            <span className="text-[32px] font-bold tracking-[-0.03em] text-[#EDF0F5] leading-none">
              {storage.wal_kb_per_hr.toFixed(1)}
            </span>
            <span className="text-[13px] font-medium text-[#687182]">KB/h</span>
          </div>
          <div className="mt-2.5 flex items-center justify-between text-[11px] text-[#7D8799] tabular-nums">
            <span>{fmtBytes(storage.wal_size_bytes)}</span>
            <span>
              {probe.kernel_fs_events} {t.zeroPoll}
            </span>
          </div>
        </ArchPanel>

        <ArchPanel bodyClassName="p-4">
          <div className="text-[11px] font-medium text-[#9AA3B2]">{t.autoModels}</div>
          <div className="mt-2 flex items-baseline gap-1.5 font-mono tabular-nums">
            <span className="text-[32px] font-bold tracking-[-0.03em] text-[#EDF0F5] leading-none">
              {fitting.models.length}
            </span>
            <span className="text-[13px] font-medium text-[#687182]">CRDT</span>
          </div>
          <div className="mt-2.5 flex items-center justify-between text-[11px] text-[#7D8799] tabular-nums">
            <span>
              {t.crdtUpdates} {fitting.consensus_updates}
            </span>
            <span>
              {t.dirtyGates} {fitting.dirty_windows_rejected}
            </span>
          </div>
        </ArchPanel>

        <ArchPanel bodyClassName="p-4">
          <div className="text-[11px] font-medium text-[#9AA3B2]">{t.medianErr}</div>
          <div className="mt-2 flex items-baseline gap-1.5 font-mono tabular-nums">
            <span className="text-[32px] font-bold tracking-[-0.03em] text-[#EDF0F5] leading-none">
              {meanErrBp !== null ? meanErrBp.toFixed(2) : "\u2014"}
            </span>
            <span className="text-[13px] font-medium text-[#687182]">bp</span>
          </div>
          <div className="mt-2.5 flex items-center justify-between text-[11px] text-[#7D8799] tabular-nums">
            <span>
              {t.anchorLease} {probe.official_probes_run}
            </span>
            <span>
              {t.skippedLabel} {probe.official_probes_skipped_by_lease}
            </span>
          </div>
        </ArchPanel>
      </div>

      {fitting.anchor_validation && (
        <ArchPanel title={t.anchorValidation} bodyClassName="overflow-x-auto">
          <table className="w-full text-right text-[12px] tabular-nums whitespace-nowrap">
            <thead className="bg-[#12151B] text-[11px] text-[#7D8799]">
              <tr>
                <th className="text-left font-medium px-4 py-2">{t.colPool}</th>
                {[
                  t.calibrationWindows,
                  t.oosMae,
                  t.anchorBias,
                  t.relativeError,
                  t.explainedCoverage,
                  t.rejectedTotal,
                ].map((label) => (
                  <th key={label} className="font-medium px-4 py-2">{label}</th>
                ))}
              </tr>
            </thead>
            <tbody className="font-mono text-[#C6CEDD] divide-y divide-white/[0.05]">
              {(["codex", "gemini", "claude"] as const).map((pool) => {
                const v = fitting.anchor_validation?.[pool];
                const rejectedText =
                  v?.total_drop_windows !== undefined
                    ? `${v.rejected_windows ?? 0} / ${v.total_drop_windows}`
                    : "—";
                return (
                  <tr key={pool} className="hover:bg-white/[0.025]">
                    <th scope="row" className="text-left px-4 py-2 font-medium uppercase tracking-wide" style={{ color: poolColor(pool) }}>
                      {pool}
                    </th>
                    <td className="px-4 py-2">{v?.windows ?? "—"}</td>
                    <td className="px-4 py-2 text-[#EDF0F5]">{fmtPct(v?.mae_pct)}</td>
                    <td className="px-4 py-2">{(v?.bias_pct ?? 0) > 0 && "+"}{fmtPct(v?.bias_pct)}</td>
                    <td className="px-4 py-2">{fmtPct(v?.rel_err_pct, 1)}</td>
                    <td className="px-4 py-2 text-[#3DD598]">{fmtPct(v?.explained_coverage_pct, 1)}</td>
                    <td className="px-4 py-2 text-[#9AA3B2]">{rejectedText}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </ArchPanel>
      )}
      <div className="grid grid-cols-1 lg:grid-cols-12 gap-3">
        <ArchPanel
          title={t.stepBurnCurve}
          className="lg:col-span-8"
          bodyClassName="p-0"
          right={
            <span className="text-[11px] font-mono text-[#7D8799]">
              {storage.total_debits_in_ram} {t.colSamples}
            </span>
          }
        >
          <div className="overflow-x-auto">
            <table className="w-full text-[12px] tabular-nums">
              <thead className="text-[11px] text-[#7D8799] border-b border-white/[0.06] bg-[#12151B]">
                <tr>
                  <th className="text-left font-medium px-4 py-2.5">{t.colModel}</th>
                  <th className="text-left font-medium px-3 py-2.5">{t.colState}</th>
                  <th className="text-right font-medium px-3 py-2.5 whitespace-nowrap">
                    {t.oosMae}<br />{t.relativeError}
                  </th>
                  <th className="text-right font-medium px-3 py-2.5 whitespace-nowrap">{t.soloMixed}</th>
                  <th className="text-right font-medium px-3 py-2.5">{t.colPrefill}</th>
                  <th className="text-right font-medium px-3 py-2.5">{t.colDecode}</th>
                  <th className="text-right font-medium px-3 py-2.5">{t.colKappa}</th>
                  <th className="text-right font-medium px-3 py-2.5 whitespace-nowrap">MAE (bp)</th>
                  <th className="text-right font-medium px-4 py-2.5">{t.colSamples}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-white/[0.05]">
                {fitting.models.map((m: FittedModelItem) => (
                  <tr key={m.model} className="hover:bg-white/[0.025] transition-colors">
                    <td className="px-4 py-2.5">
                      <div className="flex items-center gap-2">
                        <span
                          className="w-2 h-2 rounded-full shrink-0"
                          style={{ backgroundColor: poolColor(m.pool) }}
                        />
                        <span className="font-mono text-[#EDF0F5]">{m.model}</span>
                      </div>
                    </td>
                    <td className="px-3 py-2.5">
                      <FitBadge status={m.status} t={t} />
                    </td>
                    <td className="px-3 py-2 text-right font-mono text-[#EDF0F5]">
                      {fmtPct(m.oos_mae_pct)}
                      <div className="text-[11px] text-[#9AA3B2]">{fmtPct(m.oos_rel_err_pct, 1)}</div>
                    </td>
                    <td className="px-3 py-2.5 text-right font-mono whitespace-nowrap text-[#C6CEDD]">
                      {m.clean_solo_windows ?? "—"} <span className="text-[#687182]">/</span> {m.mixed_windows ?? "—"}
                    </td>
                    <td className="px-3 py-2.5 text-right font-mono text-[#C6CEDD]">
                      {m.prefill_bp.toFixed(3)}
                    </td>
                    <td className="px-3 py-2.5 text-right font-mono text-[#C6CEDD]">
                      {m.decode_bps.toFixed(4)}
                    </td>
                    <td className="px-3 py-2.5 text-right font-mono text-[#E6B84C]">
                      {m.kappa_bp_per_ktok.toFixed(3)}
                    </td>
                    <td className="px-3 py-2.5 text-right font-mono text-[#9AA3B2]">
                      {m.residual_samples > 0 ? m.mae_bp.toFixed(3) : "\u2014"}
                    </td>
                    <td className="px-4 py-2.5 text-right font-mono text-[#7D8799]">
                      {m.step_count}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </ArchPanel>

        <ArchPanel
          title={t.predictiveResidual}
          className="lg:col-span-4"
          bodyClassName="p-4 flex flex-col justify-between"
        >
          <div className="h-[156px] flex items-end gap-2.5 pt-4">
            {hist.map((cnt, i) => {
              const pct = Math.max(4, Math.round((cnt / histMax) * 100));
              return (
                <div key={i} className="flex-1 flex flex-col items-center gap-1.5 h-full justify-end">
                  <span className="text-[11px] font-mono text-[#9AA3B2] tabular-nums">{cnt}</span>
                  <div className="w-full h-[108px] flex items-end bg-[#0E1014] rounded-[4px] overflow-hidden p-[2px]">
                    <div
                      className="w-full rounded-[3px] transition-[height] duration-300"
                      style={{
                        height: `${pct}%`,
                        backgroundColor: i <= 2 ? "#3DD598" : i <= 4 ? "#E6B84C" : "#E58E52",
                        opacity: 0.85,
                      }}
                    />
                  </div>
                  <span className="text-[10.5px] font-mono text-[#7D8799]">{histLabels[i]}</span>
                </div>
              );
            })}
          </div>
          <div className="mt-4 pt-3 border-t border-white/[0.06] flex items-center justify-between text-[11px] font-mono text-[#7D8799]">
            <span>{t.fixedPointSync}</span>
            <span>Q-UBP · 10⁻⁵%</span>
          </div>
        </ArchPanel>
      </div>

      {/* Row 3: Columnar Zstd Archives Inventory */}
      <ArchPanel
        title={t.zstdArchives}
        bodyClassName="p-0"
        right={
          <button
            type="button"
            disabled={compacting}
            onClick={() => void doCompact()}
            className="arch-control inline-flex items-center gap-1.5 px-3 py-1 text-[11.5px] font-medium text-[#EDF0F5] cursor-pointer disabled:opacity-50"
          >
            <Archive className="w-3.5 h-3.5 text-[#E6B84C]" />
            {compacting ? t.compacting : t.compactNow}
          </button>
        }
      >
        <div className="overflow-x-auto">
          <table className="w-full text-[12px] tabular-nums">
            <thead className="text-[11px] text-[#7D8799] border-b border-white/[0.06] bg-[#12151B]">
              <tr>
                <th className="text-left font-medium px-4 py-2.5">{t.colBlock}</th>
                <th className="text-right font-medium px-3 py-2.5">{t.colRecs}</th>
                <th className="text-right font-medium px-3 py-2.5">{t.colRawEst}</th>
                <th className="text-right font-medium px-3 py-2.5">{t.colZstd}</th>
                <th className="text-right font-medium px-4 py-2.5">{t.colRatio}</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-white/[0.05]">
              {storage.archive_blocks.length === 0 ? (
                <tr>
                  <td colSpan={5} className="px-4 py-5 text-center text-[#687182]">
                    {t.noArchives}
                  </td>
                </tr>
              ) : (
                storage.archive_blocks.map((b) => (
                  <tr key={b.file_name} className="hover:bg-white/[0.025]">
                    <td className="px-4 py-2.5 font-mono text-[#EDF0F5]">{b.file_name}</td>
                    <td className="px-3 py-2.5 text-right font-mono text-[#C6CEDD]">{b.records}</td>
                    <td className="px-3 py-2.5 text-right font-mono text-[#9AA3B2]">
                      {fmtBytes(b.raw_json_est_bytes)}
                    </td>
                    <td className="px-3 py-2.5 text-right font-mono text-[#3DD598]">
                      {fmtBytes(b.compressed_bytes)}
                    </td>
                    <td className="px-4 py-2.5 text-right font-mono font-semibold text-[#EDF0F5]">
                      {b.ratio.toFixed(1)}×
                    </td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        </div>
      </ArchPanel>
    </div>
  );
};
